use std::fmt::Debug;
#[derive(Debug)] struct A(u32, String);
#[derive(Debug)] enum B { X, Y(Vec<u8>), Z { s: String } }
#[derive(Debug)] struct C<T: Debug>(Vec<T>, Option<Box<T>>);
fn use_dyn(x: &dyn Debug) -> String { format!("{x:?}") }
fn main() {
    let a = A(7, "seven".into());
    let b = B::Z { s: "zee".into() };
    let c = C(vec![1u32, 2, 3], Some(Box::new(4u32)));
    let ds: Vec<Box<dyn Debug>> = vec![Box::new(A(7, "seven".into())), Box::new(B::Y(vec![1, 2])), Box::new(c)];
    let mut out = String::new();
    for d in &ds { out += &use_dyn(&**d); out.push(';'); }
    out += &format!("{:?}|{:?}|{:?}", a, b, ds.len());
    println!("{out}");
}
