//! Checks the text arithmetic behind suggestions on many small random files: a diff has to produce
//! the new text, and what is left of it after some typing has to end at that same text.

use pointer_core::rebase::{Remaining, advance, apply_all, carry_over};
use pointer_core::{Position, compute_region_edits};

const PIECES: [&str; 11] = ["a", "é", "(", ")", "{", "}", " ", "\n", "\n", "x", "b"];

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    fn text(&mut self, limit: usize) -> String {
        (0..self.below(limit)).map(|_| PIECES[self.below(PIECES.len())]).collect()
    }

    /// Replace up to `limit` characters somewhere in `text`. Returns the text up to there as well.
    fn edit(&mut self, text: &str, limit: usize) -> (String, String) {
        let chars: Vec<char> = text.chars().collect();
        let from = self.below(chars.len() + 1);
        let to = (from + self.below(limit + 1)).min(chars.len());
        let before = chars[..from].iter().collect::<String>() + &self.text(5);
        let after: String = chars[to..].iter().collect();
        (format!("{before}{after}"), before)
    }
}

fn lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_owned).collect()
}

#[test]
fn edits_lead_to_the_new_text_also_after_typing_into_them() {
    let mut random = Random(88_172_645_463_325_252);
    let mut still_fit = 0;
    for _ in 0..60_000 {
        let base = random.text(12);
        let mut new = base.clone();
        for _ in 0..=random.below(2) {
            new = random.edit(&new, 3).0;
        }
        let edits = compute_region_edits(0, &lines(&base), &lines(&new), true);
        assert_eq!(apply_all(&lines(&base), &edits), lines(&new), "{base:?} to {new:?}: {edits:?}");

        let (current, before) = random.edit(&base, 0);
        let cursor = advance(Position::new(0, 0), &before);
        if let Remaining::Edits(rest) = carry_over(&lines(&base), &edits, &lines(&current), cursor) {
            still_fit += 1;
            let end = apply_all(&lines(&current), &rest);
            assert_eq!(end, lines(&new), "{base:?} to {new:?}, now {current:?} at {cursor:?}: {rest:?}");
        }
    }
    assert!(still_fit > 5_000, "only {still_fit} still fitted");
}
