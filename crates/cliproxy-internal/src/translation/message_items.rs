//! Per-item text attribution for streamed Responses `message` items.
//!
//! A Responses stream shows a message's text twice: as `response.output_text.delta`
//! events and again in the item of its `response.output_item.done`. A translator streams
//! the deltas and must show the done item's text only for a message whose text did not
//! stream, or the client gets it twice or not at all. First-party Codex reads both
//! shapes: a message streamed as deltas between `output_item.added` and `output_item.done`
//! (`codex-api/src/sse/responses.rs:780-819` `partial_answer_phase_survives_item_start_and_completion`,
//! whose delta names no item), and messages that arrive only as `output_item.done`
//! (`:821-866` `parses_items_and_completed`).
//!
//! Which message a delta belongs to is decided per item, by the item ID and output index
//! the Responses streaming events carry (`item_id`, `output_index`), so one message's
//! deltas never decide whether another message's text is shown.

use crate::protocol::json::{Kind, Res};

#[derive(Default)]
struct Message {
    serial: u64,
    id: Vec<u8>,
    output_index: Option<i64>,
    streamed: bool,
}

impl Message {
    fn has_keys(&self) -> bool {
        !self.id.is_empty() || self.output_index.is_some()
    }
}

/// The open message items of one response and whether each streamed text.
#[derive(Default)]
pub(crate) struct MessageItems {
    open: Vec<Message>,
    /// Messages seen so far; each message's `serial` is its rank.
    seen: u64,
    /// Text streamed by a delta that named no item while several messages were open.
    unattributed: bool,
}

/// The item ID (the item's `id`, else the event's `item_id`) and numeric output index of
/// a message event.
fn keys(event: &Res<'_>, item: Option<&Res<'_>>) -> (Vec<u8>, Option<i64>) {
    let mut id = item.map(|item| item.get("id").bytes().into_owned()).unwrap_or_default();
    if id.is_empty() {
        id = event.get("item_id").bytes().into_owned();
    }
    let index = event.get("output_index");
    (id, (index.kind == Kind::Number).then(|| index.int()))
}

impl MessageItems {
    /// The open message that `id` and `index` name. An ID decides when both sides have
    /// one; an output index decides when either lacks an ID.
    fn find(&self, id: &[u8], index: Option<i64>) -> Option<usize> {
        if !id.is_empty()
            && let Some(found) = self.open.iter().position(|m| m.id == id)
        {
            return Some(found);
        }
        if index.is_some()
            && let Some(found) = self
                .open
                .iter()
                .position(|m| m.output_index == index && (m.id.is_empty() || id.is_empty()))
        {
            return Some(found);
        }
        // A message announced with neither key can only be the one this event means
        // when it is the only open message.
        match self.open.as_slice() {
            [only] if !only.has_keys() => Some(0),
            _ => None,
        }
    }

    /// `response.output_item.added` for a message.
    pub(crate) fn added(&mut self, event: &Res<'_>, item: &Res<'_>) {
        let (id, output_index) = keys(event, Some(item));
        if (!id.is_empty() || output_index.is_some())
            && let Some(previous) = self.find(&id, output_index)
        {
            self.open.remove(previous);
        }
        self.seen += 1;
        self.open.push(Message {
            serial: self.seen,
            id,
            output_index,
            streamed: false,
        });
    }

    /// `response.output_text.delta` with text: the message it belongs to, as a value
    /// that differs between messages, or `None` when it cannot be told.
    pub(crate) fn streamed(&mut self, event: &Res<'_>) -> Option<u64> {
        let (id, output_index) = keys(event, None);
        if id.is_empty() && output_index.is_none() {
            return match self.open.as_mut_slice() {
                [only] => {
                    only.streamed = true;
                    Some(only.serial)
                }
                // ponytail: with several messages open, a delta that names none could
                // be any of them; the first done message without its own deltas takes
                // it. Lift by holding unkeyed text until an item claims it.
                _ => {
                    self.unattributed = true;
                    None
                }
            };
        }
        match self.find(&id, output_index) {
            Some(found) => {
                let message = &mut self.open[found];
                if message.id.is_empty() {
                    message.id = id;
                }
                message.output_index = message.output_index.or(output_index);
                message.streamed = true;
                Some(message.serial)
            }
            // The text came before (or without) the item's output_item.added.
            None => {
                self.seen += 1;
                self.open.push(Message {
                    serial: self.seen,
                    id,
                    output_index,
                    streamed: true,
                });
                Some(self.seen)
            }
        }
    }

    /// The open message an event names, as [`Self::streamed`] reports it, without
    /// changing anything; `None` when it cannot be told.
    pub(crate) fn owner(&self, event: &Res<'_>, item: Option<&Res<'_>>) -> Option<u64> {
        let (id, output_index) = keys(event, item);
        let found = if id.is_empty() && output_index.is_none() {
            (self.open.len() == 1).then_some(0)
        } else {
            self.find(&id, output_index)
        };
        found.map(|found| self.open[found].serial)
    }

    /// `response.output_item.done` for a message: true when its text already streamed,
    /// false when the done item's text is all the client will see of it.
    pub(crate) fn done(&mut self, event: &Res<'_>, item: &Res<'_>) -> bool {
        let (id, output_index) = keys(event, Some(item));
        let found = if id.is_empty() && output_index.is_none() {
            (self.open.len() == 1).then_some(0)
        } else {
            self.find(&id, output_index)
        };
        let streamed = found.is_some_and(|found| self.open.remove(found).streamed);
        if !streamed && self.unattributed {
            self.unattributed = false;
            return true;
        }
        streamed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::json as gj;

    /// Feeds `events` (Responses stream payloads) and returns, for each message
    /// `output_item.done`, whether its text had already streamed.
    fn shown(events: &[serde_json::Value]) -> Vec<bool> {
        let mut items = MessageItems::default();
        let mut out = vec![];
        for event in events {
            let raw = serde_json::to_vec(event).unwrap();
            let root = gj::parse(&raw);
            let item = root.get("item");
            match root.get("type").bytes().as_ref() {
                b"response.output_item.added" => items.added(&root, &item),
                b"response.output_text.delta" => {
                    items.streamed(&root);
                }
                b"response.output_item.done" => out.push(items.done(&root, &item)),
                other => panic!("unexpected {}", String::from_utf8_lossy(other)),
            }
        }
        out
    }

    #[test]
    fn each_message_answers_for_its_own_text() {
        use serde_json::json;
        let msg = |id: &str| json!({"type":"message","id":id,"role":"assistant","content":[]});
        let cases: Vec<(&str, Vec<serde_json::Value>, Vec<bool>)> = vec![
            (
                // First-party `parses_items_and_completed`: two done-only messages.
                "done only",
                vec![
                    json!({"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[]}}),
                    json!({"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[]}}),
                ],
                vec![false, false],
            ),
            (
                // First-party `partial_answer_phase_survives_item_start_and_completion`:
                // the delta names no item, and the one open message takes it.
                "unkeyed delta of the open message",
                vec![
                    json!({"type":"response.output_item.added","item":msg("msg_partial")}),
                    json!({"type":"response.output_text.delta","delta":"First result."}),
                    json!({"type":"response.output_item.done","item":msg("msg_partial")}),
                ],
                vec![true],
            ),
            (
                "a streamed message, then a done-only one",
                vec![
                    json!({"type":"response.output_item.added","output_index":0,"item":msg("msg_a")}),
                    json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_a","delta":"a"}),
                    json!({"type":"response.output_item.done","output_index":0,"item":msg("msg_a")}),
                    json!({"type":"response.output_item.done","output_index":1,"item":msg("msg_b")}),
                ],
                vec![true, false],
            ),
            (
                "overlapping messages, only the second streams",
                vec![
                    json!({"type":"response.output_item.added","output_index":0,"item":msg("msg_a")}),
                    json!({"type":"response.output_item.added","output_index":1,"item":msg("msg_b")}),
                    json!({"type":"response.output_text.delta","output_index":1,"item_id":"msg_b","delta":"b"}),
                    json!({"type":"response.output_item.done","output_index":0,"item":msg("msg_a")}),
                    json!({"type":"response.output_item.done","output_index":1,"item":msg("msg_b")}),
                ],
                vec![false, true],
            ),
            (
                "a delta keyed by output index only",
                vec![
                    json!({"type":"response.output_item.added","output_index":0,"item":msg("msg_a")}),
                    json!({"type":"response.output_item.added","output_index":1,"item":msg("msg_b")}),
                    json!({"type":"response.output_text.delta","output_index":0,"delta":"a"}),
                    json!({"type":"response.output_item.done","output_index":1,"item":msg("msg_b")}),
                    json!({"type":"response.output_item.done","output_index":0,"item":msg("msg_a")}),
                ],
                vec![false, true],
            ),
            (
                "text before its item was announced",
                vec![
                    json!({"type":"response.output_text.delta","output_index":2,"item_id":"msg_c","delta":"c"}),
                    json!({"type":"response.output_item.done","output_index":2,"item":msg("msg_c")}),
                    json!({"type":"response.output_item.done","output_index":3,"item":msg("msg_d")}),
                ],
                vec![true, false],
            ),
            (
                "a reused output index with another item ID is another message",
                vec![
                    json!({"type":"response.output_item.added","output_index":0,"item":msg("msg_a")}),
                    json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_a","delta":"a"}),
                    json!({"type":"response.output_item.done","output_index":0,"item":msg("msg_z")}),
                ],
                vec![false],
            ),
        ];
        for (name, events, want) in cases {
            assert_eq!(shown(&events), want, "{name}");
        }
    }
}
