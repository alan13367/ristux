//! The table of `-c`: how often each call was made, and how long it took.

use std::{collections::BTreeMap, fmt::Write, time::Duration};

#[derive(Default)]
struct Row {
    time: Duration,
    calls: u64,
    errors: u64,
}

#[derive(Default)]
pub struct Summary {
    rows: BTreeMap<String, Row>,
}

const LINE: &str = "------ ----------- ----------- --------- --------- ----------------\n";

fn line(out: &mut String, share: f64, row: &Row, name: &str) {
    let errors = match row.errors {
        0 => String::new(),
        errors => errors.to_string(),
    };
    let each = row.time.as_micros() as u64 / row.calls.max(1);
    let _ = writeln!(
        out,
        "{share:6.2} {:11.6} {each:11} {:9} {errors:>9} {name}",
        row.time.as_secs_f64(),
        row.calls
    );
}

impl Summary {
    pub fn add(&mut self, name: &str, time: Duration, is_error: bool) {
        let row = self.rows.entry(name.into()).or_default();
        row.time += time;
        row.calls += 1;
        row.errors += u64::from(is_error);
    }

    pub fn text(&self, order: &str) -> String {
        let mut rows: Vec<_> = self.rows.iter().collect();
        // Equal ones stay in the order of the alphabet.
        match order {
            "calls" => rows.sort_by_key(|(_, row)| std::cmp::Reverse(row.calls)),
            "errors" => rows.sort_by_key(|(_, row)| std::cmp::Reverse(row.errors)),
            "name" | "nothing" => {}
            "avg-time" => rows.sort_by_key(|(_, row)| {
                std::cmp::Reverse(row.time.as_nanos() / u128::from(row.calls.max(1)))
            }),
            _ => rows.sort_by_key(|(_, row)| std::cmp::Reverse(row.time)),
        }
        let mut all = Row::default();
        for (_, row) in &rows {
            all.time += row.time;
            all.calls += row.calls;
            all.errors += row.errors;
        }
        let share = |row: &Row| match all.time.is_zero() {
            true => 0.0,
            false => 100.0 * row.time.as_secs_f64() / all.time.as_secs_f64(),
        };
        let mut out = String::from("% time     seconds  usecs/call     calls    errors syscall\n");
        out += LINE;
        for (name, row) in &rows {
            line(&mut out, share(row), row, name);
        }
        out += LINE;
        line(&mut out, 100.0, &all, "total");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        let mut summary = Summary::default();
        summary.add("read", Duration::from_micros(30), false);
        summary.add("open", Duration::from_micros(60), true);
        summary.add("open", Duration::from_micros(30), false);
        let text = summary.text("time");
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(
            lines[2],
            " 75.00    0.000090          45         2         1 open"
        );
        assert_eq!(
            lines[3],
            " 25.00    0.000030          30         1           read"
        );
        assert_eq!(
            lines[5],
            "100.00    0.000120          40         3         1 total"
        );
        assert!(
            summary
                .text("calls")
                .lines()
                .nth(2)
                .unwrap()
                .ends_with("open")
        );
    }
}
