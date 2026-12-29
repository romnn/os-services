//! The times that Linux counts for all cores together.

use super::Times;

pub fn times() -> Option<Times> {
    parse(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// Reads the first line, which has a name and then the times in user, nice, system,
/// idle, iowait, irq, softirq and steal. The last one the host of a virtual machine
/// gave to others, so it does not count. The two after it are in user and nice already.
fn parse(stat: &str) -> Option<Times> {
    let mut fields = stat.lines().next()?.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let mut next = || fields.next()?.parse::<u64>().ok();
    let working = next()? + next()? + next()?;
    let waiting = next()? + next()?;
    let busy = working + next()? + next()?;
    Some(Times {
        busy,
        all: busy + waiting,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_time_of_this_computer_counts() {
        let stat = "cpu  1000 200 30 40000 5000 6 7 800 900 90\ncpu0 1 2 3 4 5 6 7 8 9 10\n";
        let expected = Times {
            busy: 1_243,
            all: 46_243,
        };
        assert_eq!(parse(stat), Some(expected));
    }

    #[test]
    fn a_line_that_is_not_whole_has_no_times() {
        for stat in ["", "cpu  1 2 3", "cpu0 1 2 3 4 5 6 7", "cpu  a b c d e f g"] {
            assert_eq!(parse(stat), None, "{stat:?}");
        }
    }
}
