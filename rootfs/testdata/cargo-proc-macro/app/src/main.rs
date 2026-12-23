use identity_macro::identity;

identity! {
    fn generated_value() -> usize {
        42
    }
}

fn main() {
    assert_eq!(generated_value(), 42);
    println!("proc-macro-ok");
}
