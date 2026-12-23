#[inline(never)]
fn check(a: bool) -> i32 {
    if a && std::mem::size_of::<u32>() == 4 { 1 } else { 2 }
}

#[inline(never)]
fn check_ne(a: bool) {
    if a && std::mem::size_of::<u32>() != 4 { println!("unexpected"); }
}

fn main() {
    println!("{}", check(true));
    check_ne(true);
}
