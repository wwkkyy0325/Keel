use crate::verification::VerificationReport;

/// One artifact the kernel observed this turn change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
}

/// One item the turn left unresolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingItem {
    pub description: String,
}

/// One round of assistant text in a turn.
///
/// A round is one model call's text. `tools` says whether that call went on to
/// ask for a tool: if it did, the text was written on the way to more work, and
/// a host may show it beside the tool rows instead of in the answer's prose
/// (ADR 0091).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerRound {
    pub text: String,
    pub tools: bool,
}

/// The user-visible result of a turn, edited as the turn progresses.
///
/// The body is every round of assistant text in this turn, in the order the
/// model wrote it, rounds separated by a blank line. A round that goes on to
/// call a tool is part of it: findings written before the next call are
/// results too, and keeping only the last round threw them away (ADR 0089).
/// Every round is also kept separately in `rounds`, which is what lets a host
/// tell the answer's prose from the commentary a tool call interrupted
/// (ADR 0091).
/// The structured fields accumulate: changes come from tool calls the kernel
/// saw, pending items from deferred work, and verification from the kernel
/// verifier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    /// Number of body revisions in this turn.
    pub revision: u32,
    pub body: String,
    /// The rounds the body was joined from, in the same order, each carrying
    /// whether it went on to call a tool.
    pub rounds: Vec<AnswerRound>,
    pub changes: Vec<Change>,
    pub pending: Vec<PendingItem>,
    pub verification: Option<VerificationReport>,
    /// Raw wrap-up report text, kept without parsing.
    pub notes: Option<String>,
    /// True when the turn ended without any body text.
    pub missing: bool,
}

impl Answer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the body with a new revision. Empty text is ignored.
    pub fn set_body(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.body = text.to_owned();
        self.rounds.clear();
        self.rounds.push(AnswerRound {
            text: text.to_owned(),
            tools: false,
        });
        self.revision = self.revision.saturating_add(1);
        self.missing = false;
    }

    /// Appends one round of the turn to the body.
    ///
    /// Rounds keep the order the model wrote them in and are separated by a
    /// blank line, so a report written before a tool call is still readable as
    /// its own paragraph. Whitespace-only rounds add nothing. `tools` says
    /// whether this round went on to call one (ADR 0091).
    pub fn append_round(&mut self, text: &str, tools: bool) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if !self.body.is_empty() {
            self.body.push_str("\n\n");
        }
        self.body.push_str(text);
        self.rounds.push(AnswerRound {
            text: text.to_owned(),
            tools,
        });
        self.revision = self.revision.saturating_add(1);
        self.missing = false;
    }

    /// Appends a round that did not call a tool.
    pub fn append_body(&mut self, text: &str) {
        self.append_round(text, false);
    }

    /// The rounds a reader should see as the answer's prose.
    ///
    /// A round that went on to call a tool was written on the way to more
    /// work: a host shows it beside the tool rows, not in front of the answer.
    /// When every round of the turn called one — a turn cut short, or one whose
    /// whole text was an announcement — the body comes back instead, so no
    /// reader that takes only this loses what the model wrote.
    pub fn reply(&self) -> String {
        let mut reply = String::new();
        for round in self.rounds.iter().filter(|round| !round.tools) {
            if !reply.is_empty() {
                reply.push_str("\n\n");
            }
            reply.push_str(&round.text);
        }
        if reply.is_empty() {
            return self.body.clone();
        }
        reply
    }

    /// The rounds whose text came before a tool call, oldest first.
    pub fn commentary(&self) -> Vec<String> {
        self.rounds
            .iter()
            .filter(|round| round.tools)
            .map(|round| round.text.clone())
            .collect()
    }

    /// Records a changed artifact once per path.
    pub fn record_change(&mut self, path: impl Into<String>) {
        let path = path.into();
        if self.changes.iter().any(|change| change.path == path) {
            return;
        }
        self.changes.push(Change { path });
    }

    /// Records an unresolved item once per description.
    pub fn record_pending(&mut self, description: impl Into<String>) {
        let description = description.into();
        if self
            .pending
            .iter()
            .any(|item| item.description == description)
        {
            return;
        }
        self.pending.push(PendingItem { description });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_a_body_replaces_it() {
        let mut answer = Answer::new();
        answer.set_body("first");
        answer.set_body("second");

        assert_eq!(answer.body, "second");
        assert_eq!(answer.revision, 2);
    }

    #[test]
    fn every_round_joins_the_body_in_order() {
        let mut answer = Answer::new();
        answer.append_body("checking the two sources");
        answer.append_body("  ");
        answer.append_body("the sources agree");

        assert_eq!(
            answer.body,
            "checking the two sources\n\nthe sources agree"
        );
        assert_eq!(answer.revision, 2, "a whitespace-only round adds nothing");
        assert!(!answer.missing);
    }

    #[test]
    fn a_fallback_body_replaces_the_rounds() {
        let mut answer = Answer::new();
        answer.append_body("a partial report");
        answer.set_body("the wrap-up report");

        assert_eq!(answer.body, "the wrap-up report");
    }

    #[test]
    fn empty_text_does_not_create_a_revision() {
        let mut answer = Answer::new();
        answer.set_body("  ");

        assert!(answer.body.is_empty());
        assert_eq!(answer.revision, 0);
        assert!(!answer.missing);
    }

    #[test]
    fn changes_are_recorded_once_per_path() {
        let mut answer = Answer::new();
        answer.record_change("src/lib.rs");
        answer.record_change("src/lib.rs");
        answer.record_change("src/main.rs");

        assert_eq!(answer.changes.len(), 2);
        assert_eq!(answer.changes[0].path, "src/lib.rs");
    }

    #[test]
    fn pending_items_are_recorded_once() {
        let mut answer = Answer::new();
        answer.record_pending("interaction 3 deferred");
        answer.record_pending("interaction 3 deferred");

        assert_eq!(answer.pending.len(), 1);
    }

    #[test]
    fn setting_a_body_clears_the_missing_flag() {
        let mut answer = Answer {
            missing: true,
            ..Answer::default()
        };
        answer.set_body("done");

        assert!(!answer.missing);
    }

    /// The shape a live turn showed: six rounds of "now do the next thing",
    /// each followed by a tool call, then the answer. The body keeps all seven
    /// (ADR 0089); the reply is the last one, and the six are commentary.
    #[test]
    fn the_reply_skips_rounds_that_went_on_to_call_a_tool() {
        let mut answer = Answer::new();
        answer.append_round("Now the change. First the core function:", true);
        answer.append_round("Now the three call sites:", true);
        answer.append_round("Now multi_edit:", true);
        answer.append_round("## 结论：改好了", false);

        assert_eq!(
            answer.body,
            "Now the change. First the core function:\n\nNow the three call sites:\n\n\
             Now multi_edit:\n\n## 结论：改好了"
        );
        assert_eq!(answer.reply(), "## 结论：改好了");
        assert_eq!(
            answer.commentary(),
            vec![
                "Now the change. First the core function:".to_owned(),
                "Now the three call sites:".to_owned(),
                "Now multi_edit:".to_owned(),
            ]
        );
    }

    /// A turn that ended on a tool call has no prose round; the reply falls
    /// back to the body so a host that shows only it still shows something.
    #[test]
    fn a_turn_whose_every_round_called_a_tool_replies_with_the_body() {
        let mut answer = Answer::new();
        answer.append_round("checking the tree", true);
        answer.append_round("still checking", true);

        assert_eq!(answer.reply(), "checking the tree\n\nstill checking");
        assert_eq!(answer.commentary().len(), 2);
    }

    #[test]
    fn a_fallback_body_is_one_round_of_the_reply() {
        let mut answer = Answer::new();
        answer.append_round("an announcement", true);
        answer.set_body("the wrap-up report");

        assert_eq!(answer.reply(), "the wrap-up report");
        assert!(answer.commentary().is_empty());
    }
}
