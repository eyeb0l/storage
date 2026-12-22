//! What Storage cleared before, read back from its log.
//!
//! Caches of things that are still in use come back, often within minutes, and then clearing them
//! frees nothing for long. The log is the evidence: a path that was cleared and is here again.

use serde::Serialize;
use std::collections::HashMap;

/// The last time a path was cleared, and how often it has been.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Cleared {
    /// Unix seconds.
    pub at: i64,
    pub size: u64,
    pub times: u32,
}

/// By absolute path, everything the log says was removed. A line is
/// `time ⇥ result ⇥ recommendation ⇥ size ⇥ path`, where the path is a command for things a tool
/// removes; those, and whatever failed or had already gone, aren't in the result.
pub fn cleared(log: &str) -> HashMap<&str, Cleared> {
    let mut found: HashMap<&str, Cleared> = HashMap::new();
    for line in log.lines() {
        let mut fields = line.splitn(5, '\t');
        let (Some(at), Some(result), Some(_), Some(size), Some(path)) =
            (fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(at), Ok(size)) = (at.parse(), size.parse()) else { continue };
        if matches!(result, "delete" | "trash") && path.starts_with('/') {
            let times = found.get(path).map_or(0, |c| c.times) + 1;
            found.insert(path, Cleared { at, size, times });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_says_what_came_back() {
        let log = "100\tdelete\tnpm\t500\t/h/.npm/_cacache\n\
                   150\tcommand\tsimulators\t900\txcrun simctl delete X\n\
                   200\tFAILED (in use)\tnpm\t510\t/h/.npm/_cacache\n\
                   300\ttrash\ttoolcaches\t70\t/h/.cache/a folder\n\
                   400\tdelete\tnpm\t520\t/h/.npm/_cacache\n\
                   450\tgone\tnpm\t520\t/h/.npm/_cacache\n\
                   half a li";
        let found = cleared(log);
        assert_eq!(found["/h/.npm/_cacache"], Cleared { at: 400, size: 520, times: 2 });
        assert_eq!(found["/h/.cache/a folder"], Cleared { at: 300, size: 70, times: 1 });
        assert_eq!(found.len(), 2);
    }
}
