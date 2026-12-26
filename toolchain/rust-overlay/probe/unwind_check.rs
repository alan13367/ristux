//! Checks what happens after a panic: destructors run, and the program can go on.
//!
//! `rustc unwind_check.rs` makes a program that says how many checks failed, and
//! `rustc --test unwind_check.rs` one with tests, of which two are meant to fail.

use std::{
    backtrace::{Backtrace, BacktraceStatus},
    cell::RefCell,
    panic::{self, AssertUnwindSafe, catch_unwind, resume_unwind},
    process::{Command, ExitCode},
    sync::{Arc, Mutex, mpsc},
    thread,
};

thread_local! {
    static DROPPED: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

struct Noted(u32);

impl Drop for Noted {
    fn drop(&mut self) {
        DROPPED.with_borrow_mut(|dropped| dropped.push(self.0));
    }
}

fn dropped() -> Vec<u32> {
    DROPPED.with_borrow_mut(std::mem::take)
}

#[inline(never)]
fn deep(level: u32) -> u32 {
    let noted = Noted(level);
    if level == 0 {
        panic!("at the bottom");
    }
    deep(level - 1) + noted.0
}

/// Keeps many values in registers that a function has to leave as they were.
#[inline(never)]
fn with_many_values(seed: u64) -> (u64, bool) {
    let values: [u64; 8] = std::array::from_fn(|index| std::hint::black_box(seed * (index as u64 + 3)));
    let [a, b, c, d, e, f, g, h] = values;
    let has_failed = catch_unwind(|| deep(5)).is_err();
    let sum = a ^ b.rotate_left(1) ^ c.rotate_left(2) ^ d.rotate_left(3) ^ e.rotate_left(4);
    (sum ^ f.rotate_left(5) ^ g.rotate_left(6) ^ h.rotate_left(7), has_failed)
}

fn expected(seed: u64) -> u64 {
    (0..8u32).fold(0, |sum, index| sum ^ (seed * (u64::from(index) + 3)).rotate_left(index))
}

struct Failing;

impl Drop for Failing {
    fn drop(&mut self) {
        panic!("in a destructor");
    }
}

struct Checks {
    done: u32,
    failed: u32,
}

impl Checks {
    fn is<T: PartialEq + std::fmt::Debug>(&mut self, what: &str, found: T, wanted: T) {
        self.done += 1;
        if found != wanted {
            self.failed += 1;
            println!("FAILED: {what}: {found:?} instead of {wanted:?}");
        }
    }
}

fn text_of(panic: Box<dyn std::any::Any + Send>) -> String {
    match panic.downcast::<String>() {
        Ok(text) => *text,
        Err(panic) => panic.downcast::<&str>().map_or_else(|_| "?".into(), |text| text.to_string()),
    }
}

fn check(checks: &mut Checks) {
    let result = catch_unwind(|| deep(3)).map_err(text_of);
    checks.is("a caught panic", result, Err("at the bottom".to_owned()));
    checks.is("what was dropped", dropped(), vec![0, 1, 2, 3]);

    for seed in 1..200 {
        checks.is("values after a panic", with_many_values(seed), (expected(seed), true));
    }
    dropped();

    let number = 7;
    let result = catch_unwind(|| panic!("number {number}")).map_err(text_of);
    checks.is("with a number", result, Err::<(), _>("number 7".to_owned()));
    let result = catch_unwind(|| [1, 2, 3][std::hint::black_box(5)]).map_err(text_of);
    let wanted = "index out of bounds: the len is 3 but the index is 5";
    checks.is("out of bounds", result, Err(wanted.to_owned()));
    let result = catch_unwind(|| 1 / std::hint::black_box(0)).map_err(text_of);
    checks.is("division", result, Err("attempt to divide by zero".to_owned()));

    // One inside of another
    let mut order = Vec::new();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let _outer = Noted(1);
        let inner = catch_unwind(|| {
            let _inner = Noted(2);
            panic!("inner");
        });
        order.push(text_of(inner.unwrap_err()));
        resume_unwind(Box::new("outer"));
    }));
    order.push(text_of(result.unwrap_err()));
    checks.is("panics in panics", order, vec!["inner".to_owned(), "outer".to_owned()]);
    checks.is("dropped by them", dropped(), vec![2, 1]);
    let result = catch_unwind(|| {
        let _last = Noted(4);
        let _failing = Failing;
        let _first = Noted(3);
    });
    checks.is("in a destructor", result.map_err(text_of), Err("in a destructor".to_owned()));
    checks.is("the others are dropped", dropped(), vec![3, 4]);

    // Threads
    let results: Vec<_> = (0..16)
        .map(|index| thread::spawn(move || if index % 2 == 0 { index } else { panic!("{index}") }))
        .map(|thread| thread.join().map_err(text_of))
        .collect();
    let is_right = |(index, result): (usize, &Result<usize, String>)| match index % 2 {
        0 => *result == Ok(index),
        _ => *result == Err(index.to_string()),
    };
    checks.is("threads", results.iter().enumerate().all(is_right), true);
    let shared = Arc::new(Mutex::new(5));
    let other = Arc::clone(&shared);
    let _ = thread::spawn(move || {
        let _guard = other.lock().unwrap();
        panic!("with a lock");
    })
    .join();
    checks.is("a poisoned lock", shared.lock().is_err(), true);
    let (sender, receiver) = mpsc::channel::<u32>();
    let _ = thread::spawn(move || {
        let _sender = sender;
        panic!("before sending");
    })
    .join();
    checks.is("a closed channel", receiver.recv().is_err(), true);
    let scoped = catch_unwind(|| thread::scope(|scope| _ = scope.spawn(|| panic!("scoped"))));
    checks.is("a scope", scoped.is_err(), true);

    let trace = Backtrace::force_capture();
    checks.is("a backtrace", trace.status(), BacktraceStatus::Captured);
    let text = trace.to_string();
    checks.is("it has names", text.contains("unwind_check::check"), true);
    checks.is("and the start", text.contains("unwind_check::main"), true);
    checks.is("many times", (0..20_000).all(|_| catch_unwind(|| resume_unwind(Box::new(1))).is_err()), true);
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("panic") => {
            let _noted = Noted(0);
            panic!("the end");
        }
        Some("twice") => {
            let _failing = Failing;
            panic!("first");
        }
        _ => {}
    }
    let mut checks = Checks { done: 0, failed: 0 };
    let old = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    check(&mut checks);
    panic::set_hook(old);

    let run = |argument: &str| {
        let program = std::env::current_exe().unwrap();
        let output = Command::new(program).arg(argument).output().unwrap();
        (output.status, String::from_utf8_lossy(&output.stderr).into_owned())
    };
    let (status, errors) = run("panic");
    checks.is("a panic of the program", status.code(), Some(101));
    checks.is("its message", errors.contains("the end"), true);
    let (status, errors) = run("twice");
    checks.is("two panics end it", status.code(), None);
    checks.is("and say so", errors.contains("panic in a destructor during cleanup"), true);
    println!("unwind_check: {} checks, {} failed", checks.done, checks.failed);
    ExitCode::from(u8::from(checks.failed > 0))
}

#[cfg(test)]
mod tests {
    #[test]
    fn passes() {
        assert_eq!(1 + 1, 2);
    }

    #[test]
    #[should_panic(expected = "on purpose")]
    fn panics() {
        panic!("on purpose");
    }

    #[test]
    fn fails() {
        assert_eq!(1 + 1, 3, "this one is meant to fail");
    }

    #[test]
    fn returns_an_error() -> Result<(), String> {
        Err("this one, too".into())
    }

    #[test]
    #[ignore]
    fn is_ignored() {}
}
