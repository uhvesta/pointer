//! Working out in a conversation what to build. Each answer ends with the goal as it stands by then,
//! so the talk is boiled down as it goes and nothing depends on a last step. The goal takes effect
//! only when the user says so.

use pointer_core::{CompiledPrompt, PromptFormat};

const SYSTEM: &str = "\
You help a developer work out what they are about to build or change, before they write it. They write \
the code themselves afterwards, with a completion engine that goes by the goal you two agree on.

Talk like a colleague, in plain words and at most 100 of them:
- Ask about what would change the code and isn't clear yet: what it is for, what decides between two \
ways, limits, what it must do with nothing set. One or two questions at a time, each with what you \
would choose and why in a few words, so that a \"yes\" can answer it.
- Don't ask what the project or the talk already answers. Point out what doesn't fit together.
- When nothing important is open, say so and stop asking.
- Write no code, and don't offer to.

End every answer with the goal as it stands:
<goal>
What is being built or changed, in a sentence.
- One short line for each decision or limit.
</goal>

What goes into the goal:
- Only what they said or agreed to. An idea of yours that they haven't answered is not a decision, and \
an open question is none either.
- Names, numbers and conditions exactly as they put them. Their latest word counts.
- What they changed in it by hand stays as they wrote it.
- At most 150 words, and nothing about the talk itself.";

/// The goal holds what was decided, so what was said long ago can go.
const MOST_TALK_CHARS: usize = 8_000;
const MOST_TOKENS: u32 = 1_000;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Turn {
    said: String,
    answered: String,
}

/// The conversation since the user opened it.
#[derive(Debug, Default)]
pub struct Chat {
    turns: Vec<Turn>,
    /// Goes up when the user starts over, so that an answer from before is not added.
    round: u64,
}

/// What came back from the model.
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
    /// `None` when the model left it out, or was cut off in the middle of it.
    pub goal: Option<String>,
}

impl Chat {
    pub fn start_over(&mut self) {
        self.turns.clear();
        self.round += 1;
    }

    pub fn round(&self) -> u64 {
        self.round
    }

    /// `goal` is how it reads now, with whatever the user changed in it.
    pub fn prompt(&self, said: &str, goal: &str, project: &str, notes: &[(String, String)]) -> CompiledPrompt {
        let mut prompt = format!("### The project\n{project}");
        for (name, text) in notes {
            prompt.push_str(&format!(
                "\n{name}, which was written by whoever works on the project. It tells you how things are done \
                 there, not what this developer wants now:\n```\n{text}\n```\n"
            ));
        }
        let goal = if goal.trim().is_empty() { "(nothing yet)" } else { goal.trim() };
        prompt.push_str(&format!("\n### The goal as it stands\n<goal>\n{goal}\n</goal>\n\n### The talk\n"));
        let mut left = MOST_TALK_CHARS;
        let recent = self.turns.iter().rev().take_while(|turn| {
            let length = turn.said.len() + turn.answered.len();
            let fits = length <= left;
            left = left.saturating_sub(length);
            fits
        });
        let recent: Vec<&Turn> = recent.collect();
        for turn in recent.into_iter().rev() {
            prompt.push_str(&format!("Developer: {}\n\nYou: {}\n\n", turn.said, turn.answered));
        }
        prompt.push_str(&format!("Developer: {said}\n\nYou:"));
        CompiledPrompt { system: SYSTEM.to_owned(), ..CompiledPrompt::new(PromptFormat::EditSpan, prompt, MOST_TOKENS) }
    }

    pub fn add(&mut self, said: &str, answer: &Answer) {
        self.turns.push(Turn { said: said.to_owned(), answered: answer.text.clone() });
    }
}

/// Tell the answer from the goal at the end of it.
pub fn read_answer(reply: &str) -> Answer {
    let (text, rest) = reply.rsplit_once("<goal>").unwrap_or((reply, ""));
    let goal = rest.split_once("</goal>").map(|(goal, _)| goal.trim().to_owned());
    let text = text.trim().trim_start_matches("You:").trim().to_owned();
    Answer { text, goal: goal.filter(|goal| !goal.is_empty() && goal != "(nothing yet)") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_told_from_the_goal() {
        let reply = "SQLite is fine for that. Which port?\n\n<goal>\nA todo server.\n- SQLite in dev\n</goal>\n";
        let answer = read_answer(reply);
        assert_eq!(answer.text, "SQLite is fine for that. Which port?");
        assert_eq!(answer.goal.as_deref(), Some("A todo server.\n- SQLite in dev"));
        // Cut off, left out, or empty.
        for reply in ["Which port?\n<goal>\nA todo", "Which port?", "Which port?\n<goal>\n(nothing yet)\n</goal>"] {
            assert_eq!(read_answer(reply), Answer { text: "Which port?".into(), goal: None });
        }
    }

    #[test]
    fn the_prompt_has_the_goal_as_the_user_left_it_and_the_latest_talk() {
        let mut chat = Chat::default();
        let prompt = |chat: &Chat, said: &str, goal: &str| chat.prompt(said, goal, "There is no code yet.\n", &[]).prompt;
        assert!(prompt(&chat, "a todo server", "").contains("(nothing yet)"));
        chat.add("a todo server", &Answer { text: "Which database?".into(), goal: None });
        let next = prompt(&chat, "SQLite", "A todo server, by hand.");
        assert!(next.ends_with("Developer: a todo server\n\nYou: Which database?\n\nDeveloper: SQLite\n\nYou:"), "{next}");
        assert!(next.contains("<goal>\nA todo server, by hand.\n</goal>"));

        chat.add(&"x".repeat(MOST_TALK_CHARS), &Answer { text: "Well.".into(), goal: None });
        chat.add("PostgreSQL then", &Answer { text: "Fine.".into(), goal: None });
        let next = prompt(&chat, "go", "");
        assert!(next.contains("PostgreSQL then") && !next.contains("Which database?") && !next.contains("xxx"));
        chat.start_over();
        assert!(!prompt(&chat, "go", "").contains("PostgreSQL"));
    }
}
