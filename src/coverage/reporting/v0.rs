//! Preserve the mangled form, including the instantiating crate and impl
//! disambiguators that a demangled display name can omit.
//! See <https://doc.rust-lang.org/rustc/symbol-mangling/v0.html>.

const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

// v0 encodes zero as "_" and positive offsets as base62(offset - 1) followed by "_".
fn backref_offset(digits: &str) -> Option<usize> {
    if digits.is_empty() {
        return Some(0);
    }
    let mut n = 0usize;
    for byte in digits.bytes() {
        let digit = DIGITS.iter().position(|&d| d == byte)?;
        n = n.checked_mul(62)?.checked_add(digit)?;
    }
    n.checked_add(1)
}

fn push_base62(out: &mut String, n: usize) {
    if n >= 62 {
        push_base62(out, n / 62);
    }
    out.push(DIGITS[n % 62] as char);
}

fn skip_number(input: &str, tag: char) -> Option<&str> {
    match input.strip_prefix(tag) {
        Some(rest) => Some(rest.split_once('_')?.1),
        None => Some(input),
    }
}

fn skip_identifier(input: &str) -> Option<&str> {
    let input = input.strip_prefix('u').unwrap_or(input);
    let digits = if input.starts_with('0') {
        1
    } else {
        input.bytes().take_while(u8::is_ascii_digit).count()
    };
    let len = input[..digits].parse::<usize>().ok()?;
    let rest = &input[digits..];
    rest.strip_prefix('_').unwrap_or(rest).get(len..)
}

// Walk the grammar without following references. Both 'B' and 'Cs' can also
// be literal identifier text, and base62 numbers can contain any letter.
// Paths are a subset of types, so both use the same stack entry.
#[derive(Clone, Copy)]
enum Part {
    InstantiatingCrate,
    Type,
    Ident,
    Args,
    Const,
    Consts,
    Variant,
    Fields,
    Traits,
    Pat,
    Pats,
}

pub(super) fn strip_hashes(name: &str) -> Option<String> {
    use Part::*;

    let body = name
        .strip_prefix("_R")
        .or_else(|| name.strip_prefix("__R"))
        .or_else(|| name.strip_prefix('R'))?;
    if !body.contains("Cs") {
        return None;
    }
    let prefix_len = name.len() - body.len();
    let mut out = String::with_capacity(name.len());
    out.push_str(&name[..prefix_len]);
    let mut input = body;
    let mut pending = vec![InstantiatingCrate, Type];
    let mut offsets = vec![0; body.len()];

    while let Some(part) = pending.pop() {
        if let InstantiatingCrate = part {
            if input.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
                pending.push(Type);
            }
            continue;
        }
        let before = input;
        let pos = body.len() - input.len();
        let tag = *input.as_bytes().first()?;
        input = input.get(1..)?;
        if matches!(part, Type | Const) {
            // Backrefs count bytes after the prefix. A rewritten reference can
            // itself change width, so record each target's actual output offset.
            offsets[pos] = out.len();
        }
        match (part, tag) {
            (Type | Const, b'B') => {
                let (digits, rest) = input.split_once('_')?;
                let target = backref_offset(digits)?;
                let offset = offsets[..pos].get(target)?.checked_sub(prefix_len)?;
                out.push('B');
                if offset > 0 {
                    push_base62(&mut out, offset - 1);
                }
                out.push('_');
                input = rest;
                continue;
            }
            (Type, b'C') => {
                input = skip_number(input, 's')?;
                out.push('C');
                pending.push(Ident);
                continue;
            }
            (Ident, _) => input = skip_identifier(skip_number(before, 's')?)?,
            (Type, b'N') => {
                input = input.get(1..)?; // namespace
                pending.extend([Ident, Type]);
            }
            (Type, b'M' | b'X') => {
                input = skip_number(input, 's')?;
                if tag == b'X' {
                    pending.push(Type);
                }
                pending.extend([Type, Type]);
            }
            (Type, b'Y') => pending.extend([Type, Type]),
            (Type, b'I') => pending.extend([Args, Type]),
            (Type, b'T') => pending.push(Args),
            (Type, b'A') => pending.extend([Const, Type]),
            (Type, b'R' | b'Q') => {
                input = skip_number(input, 'L')?;
                pending.push(Type);
            }
            (Type, b'S' | b'P' | b'O' | b'w') => pending.push(Type),
            (Type, b'F') => {
                input = skip_number(input, 'G')?;
                input = input.strip_prefix('U').unwrap_or(input);
                if let Some(abi) = input.strip_prefix('K') {
                    input = match abi.strip_prefix('C') {
                        Some(rest) => rest,
                        None => skip_identifier(abi)?,
                    };
                }
                pending.extend([Type, Args]);
            }
            (Type, b'D') => {
                input = skip_number(input, 'G')?;
                pending.extend([Type, Traits]);
            }
            (Type, b'L') => input = input.split_once('_')?.1,
            (Type, b'W') => pending.extend([Pat, Type]),
            (Type, b'a'..=b'z') | (Const, b'p') => {}
            (Const, b'R' | b'Q') => pending.push(Const),
            (Const, b'A' | b'T') => pending.push(Consts),
            (Const, b'V') => pending.extend([Variant, Type]),
            (Const, b'a'..=b'z') => input = input.split_once('_')?.1,
            (Variant, b'U') | (Pat, b'N') => {}
            (Variant, b'T') => pending.push(Consts),
            (Variant, b'S') => pending.push(Fields),
            (Pat, b'R') => pending.extend([Const, Const]),
            (Pat, b'O') => pending.push(Pats),
            (Args | Consts | Fields | Traits | Pats, b'E') => {}
            (Args, b'K') => pending.extend([Args, Const]),
            (Traits, b'p') => {
                input = skip_identifier(input)?;
                if let Some(rest) = input.strip_prefix('K') {
                    input = rest;
                    pending.extend([Traits, Const]);
                } else {
                    pending.extend([Traits, Type]);
                }
            }
            (Args | Consts | Fields | Traits | Pats, _) => {
                input = before;
                pending.push(part);
                match part {
                    Consts => pending.push(Const),
                    Fields => pending.extend([Const, Ident]),
                    Pats => pending.push(Pat),
                    _ => pending.push(Type),
                }
                continue;
            }
            _ => return None,
        }
        out.push_str(&before[..before.len() - input.len()]);
    }
    out.push_str(input);
    Some(out)
}
