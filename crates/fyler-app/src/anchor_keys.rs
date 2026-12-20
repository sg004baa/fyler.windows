//! Match only the configured Anchor toggle while the sidebar owns key focus.
use fyler_core::{editor::KeyInput, keymap::KeySequence};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Match {
    None,
    Prefix,
    Full,
}

#[derive(Default)]
pub(crate) struct Chord {
    keys: Vec<KeyInput>,
    last: Option<Instant>,
}

impl Chord {
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.last = None;
    }

    pub(crate) fn push(&mut self, key: KeyInput, bindings: &[KeySequence], now: Instant) -> Match {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) >= TIMEOUT)
        {
            self.clear();
        }
        self.keys.push(key);
        let mut longest = self.check(bindings);
        if longest == Match::None && self.keys.len() > 1 {
            // The terminal stroke may also be the start of a fresh chord.
            self.keys.drain(..self.keys.len() - 1);
            longest = self.check(bindings);
        }
        if longest == Match::Prefix {
            self.last = Some(now);
        } else {
            self.clear();
        }
        longest
    }

    fn check(&self, bindings: &[KeySequence]) -> Match {
        if bindings.iter().any(|binding| binding.0 == self.keys) {
            Match::Full
        } else if bindings
            .iter()
            .any(|binding| binding.0.starts_with(&self.keys))
        {
            Match::Prefix
        } else {
            Match::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyler_core::editor::{Key, Modifiers};

    fn key(ch: char) -> KeyInput {
        KeyInput {
            key: Key::Char(ch),
            mods: Modifiers::default(),
        }
    }

    #[test]
    fn configured_chord_toggles_without_forwarding_unrelated_keys() {
        let mut chord = Chord::default();
        let bindings = [KeySequence(vec![key(';'), key('a')])];
        let now = Instant::now();
        assert_eq!(chord.push(key(','), &bindings, now), Match::None);
        assert_eq!(chord.push(key(';'), &bindings, now), Match::Prefix);
        assert_eq!(chord.push(key('j'), &bindings, now), Match::None);
        assert_eq!(chord.push(key('a'), &bindings, now), Match::None);
        assert_eq!(chord.push(key(';'), &bindings, now), Match::Prefix);
        assert_eq!(chord.push(key('a'), &bindings, now), Match::Full);
        assert_eq!(chord.push(key(';'), &bindings, now), Match::Prefix);
        assert_eq!(chord.push(key('a'), &bindings, now + TIMEOUT), Match::None);
    }
}
