//! Removes agy's goal markers from streamed reply text.
//!
//! When a prompt mentions `/goal`, agy tells the model to end its reply with an
//! HTML comment that agy's stop hook looks for. agy still streams the comment
//! to the client, where it would read as part of the answer.

const GOAL_MARKERS: [&str; 2] = ["<!-- GOAL_COMPLETE -->", "<!-- GOAL_CANCELLED -->"];

#[derive(Default)]
pub(super) struct GoalMarkerFilter {
    /// The end of the text so far, held back while it could still grow into a
    /// marker split across chunks.
    held: String,
    /// The last released character was a backtick, so a marker coming next is
    /// inline code: a reply talking about the marker, not signalling with it.
    after_backtick: bool,
}

impl GoalMarkerFilter {
    /// Adds a chunk and returns the text that is ready to show.
    pub(super) fn push(&mut self, chunk: &str) -> String {
        let mut text = std::mem::take(&mut self.held);
        text.push_str(chunk);
        let mut ready = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find('<') {
            self.release(&mut ready, &rest[..at]);
            rest = &rest[at..];
            if !self.after_backtick {
                if let Some(after) = GOAL_MARKERS
                    .iter()
                    .find_map(|marker| rest.strip_prefix(marker))
                {
                    rest = after;
                    continue;
                }
                if GOAL_MARKERS.iter().any(|marker| marker.starts_with(rest)) {
                    self.held = rest.to_owned();
                    return ready;
                }
            }
            self.release(&mut ready, &rest[..1]);
            rest = &rest[1..];
        }
        self.release(&mut ready, rest);
        ready
    }

    /// Ends the text block, returning a held tail that never became a marker.
    pub(super) fn finish(&mut self) -> String {
        std::mem::take(self).held
    }

    fn release(&mut self, ready: &mut String, text: &str) {
        if !text.is_empty() {
            self.after_backtick = text.ends_with('`');
            ready.push_str(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(chunks: &[&str]) -> String {
        let mut filter = GoalMarkerFilter::default();
        let mut text: String = chunks.iter().map(|chunk| filter.push(chunk)).collect();
        text.push_str(&filter.finish());
        text
    }

    #[test]
    fn removes_markers_wherever_chunks_split_them() {
        for marker in GOAL_MARKERS {
            let reply = format!("完成。{marker}\nbye");
            assert_eq!(filter(&[&reply]), "完成。\nbye");
            for (at, _) in reply.char_indices() {
                let (head, tail) = reply.split_at(at);
                assert_eq!(filter(&[head, tail]), "完成。\nbye", "split at {at}");
            }
            let chars: Vec<String> = reply.chars().map(String::from).collect();
            let chars: Vec<&str> = chars.iter().map(String::as_str).collect();
            assert_eq!(filter(&chars), "完成。\nbye");
        }
    }

    #[test]
    fn keeps_everything_that_is_not_a_marker() {
        for text in [
            "a < b and Vec<u8>",
            "<!-- TODO -->",
            "<!-- GOAL_COMPLETED -->",
            "<<!-- GOAL_",
            "agy looks for `<!-- GOAL_COMPLETE -->` in the reply",
        ] {
            assert_eq!(filter(&[text]), text);
            for (at, _) in text.char_indices() {
                let (head, tail) = text.split_at(at);
                assert_eq!(filter(&[head, tail]), text, "split at {at}");
            }
        }
    }

    #[test]
    fn holds_back_only_a_possible_marker() {
        let mut filter = GoalMarkerFilter::default();
        assert_eq!(filter.push("Done.\n\n<!-- GOAL"), "Done.\n\n");
        assert_eq!(filter.push("S -->"), "<!-- GOALS -->");
        assert_eq!(filter.finish(), "");
    }
}
