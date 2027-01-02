//! Bounded pages of the user's structured answers, beside the message body's own pages.
use super::ToolOutput;
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::channels::{QuestionAnswer, QuestionAnswers};
use serde::Deserialize;
use serde_json::{Value, json};

/// Escaped answer text on one page. A selected label is never split, so one can exceed it.
const PAGE_BYTES: usize = 4096;

/// Run a tool call, and page any structured answers that it returns.
pub(super) fn paged(
    name: &str,
    mut arguments: Value,
    call: impl FnOnce(Value) -> Result<ToolOutput>,
) -> Result<ToolOutput> {
    if name != "channel_read" {
        return call(arguments);
    }
    let offset = arguments
        .as_object_mut()
        .and_then(|fields| fields.remove("answers_offset"))
        .map(|offset| {
            offset
                .as_u64()
                .and_then(|offset| usize::try_from(offset).ok())
                .context("answers_offset must be a non-negative integer")
        })
        .transpose()?;
    ensure!(
        offset.is_none() || arguments.get("offset").is_none(),
        "use offset for the text or answers_offset for the answers, not both"
    );
    match call(arguments)? {
        ToolOutput::Json(mut reply) => {
            present(&mut reply, offset)?;
            Ok(ToolOutput::Json(reply))
        }
        output => Ok(output),
    }
}

fn present(reply: &mut Value, offset: Option<usize>) -> Result<()> {
    let Some(answers) = reply.pointer("/question_answer/answers") else {
        if offset.is_some() {
            bail!("this message has no structured answers");
        }
        return Ok(());
    };
    let answers = QuestionAnswers::deserialize(answers).context("invalid structured answers")?;
    let (answers, next) = page(&answers, offset.unwrap_or(0))?;
    reply["question_answer"]["answers"] = json!(answers);
    reply["question_answer"]["next_answers_offset"] = json!(next);
    if offset.is_some()
        && let Some(reply) = reply.as_object_mut()
    {
        // This continues the answers, so it must not look like the first page of the text.
        for field in ["text", "next_offset", "attachment_labels"] {
            reply.remove(field);
        }
    }
    Ok(())
}

/// The answers from `offset`, counted in bytes of their labels and text in order.
fn page(answers: &QuestionAnswers, offset: usize) -> Result<(QuestionAnswers, Option<usize>)> {
    let mut page = QuestionAnswers::new();
    let mut room = PAGE_BYTES;
    let mut position = 0;
    for (id, answer) in answers {
        for label in &answer.selected {
            let end = position + label.len();
            if end > offset {
                ensure!(position >= offset, "invalid answers_offset");
                if escaped(label) > room && !page.is_empty() {
                    return Ok((page, Some(position)));
                }
                room = room.saturating_sub(escaped(label));
                entry(&mut page, id).selected.push(label.clone());
            }
            position = end;
        }
        for (text, field) in [
            (&answer.other, (|answer| &mut answer.other) as Field),
            (&answer.text, |answer| &mut answer.text),
        ] {
            let Some(text) = text else { continue };
            let start = offset.saturating_sub(position).min(text.len());
            let rest = text.get(start..).context("invalid answers_offset")?;
            let part = prefix(rest, room);
            if !part.is_empty() {
                room -= escaped(part);
                *field(entry(&mut page, id)) = Some(part.to_owned());
            }
            if part.len() < rest.len() {
                return Ok((page, Some(position + start + part.len())));
            }
            position += text.len();
        }
    }
    ensure!(offset == 0 || offset < position, "invalid answers_offset");
    Ok((page, None))
}

type Field = fn(&mut QuestionAnswer) -> &mut Option<String>;

fn entry<'a>(page: &'a mut QuestionAnswers, id: &str) -> &'a mut QuestionAnswer {
    page.entry(id.to_owned()).or_default()
}

fn character(c: char) -> usize {
    c.len_utf8() + usize::from(matches!(c, '"' | '\\' | '\n' | '\t'))
}

/// Size in JSON. Answers can hold no other control characters.
fn escaped(text: &str) -> usize {
    text.chars().map(character).sum()
}

fn prefix(text: &str, mut room: usize) -> &str {
    let end = text.char_indices().find_map(|(index, c)| {
        let Some(left) = room.checked_sub(character(c)) else {
            return Some(index);
        };
        room = left;
        None
    });
    &text[..end.unwrap_or(text.len())]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reassemble(answers: &QuestionAnswers) -> (QuestionAnswers, usize) {
        let (mut whole, mut pages, mut next) = (QuestionAnswers::new(), 0, Some(0));
        while let Some(offset) = next {
            let (part, following) = page(answers, offset).unwrap();
            pages += 1;
            assert!(following.is_none_or(|following| following > offset));
            for (id, answer) in part {
                let entry = entry(&mut whole, &id);
                entry.selected.extend(answer.selected);
                for (whole, part) in [
                    (&mut entry.other, answer.other),
                    (&mut entry.text, answer.text),
                ] {
                    if let Some(part) = part {
                        whole.get_or_insert_default().push_str(&part);
                    }
                }
            }
            next = following;
        }
        (whole, pages)
    }

    fn answers(value: Value) -> QuestionAnswers {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn every_page_is_bounded_and_together_they_are_the_exact_answer() {
        let long = "\"é👩‍🚀\\漢\n".repeat(260);
        for shift in 0..8 {
            let whole = answers(json!({
                "a-pick": {"selected": ["Above", "漢字"], "other": format!("{}{long}", "x".repeat(shift))},
                "b-short": {"selected": ["Yes"]},
                "c-why": {"text": long},
            }));
            let (reassembled, pages) = reassemble(&whole);
            assert_eq!(reassembled, whole);
            assert!(pages > 2, "{pages}");
            let mut next = Some(0);
            while let Some(offset) = next {
                let (part, following) = page(&whole, offset).unwrap();
                let bytes = serde_json::to_string(&part).unwrap().len();
                assert!(bytes <= PAGE_BYTES + 256, "{bytes}");
                next = following;
            }
        }
    }

    #[test]
    fn a_label_is_never_split_and_an_offset_must_come_from_a_page() {
        let label = |c: &str| c.repeat(3000);
        let whole = answers(json!({
            "many": {"selected": [label("a"), label("b"), "c".repeat(5000)], "other": "é"},
        }));
        let (first, next) = page(&whole, 0).unwrap();
        assert_eq!(first["many"].selected, [label("a")]);
        assert_eq!(next, Some(3000));
        assert_eq!(reassemble(&whole).0, whole);
        for offset in [1, 2999, 11_001, 11_002, usize::MAX] {
            assert!(page(&whole, offset).is_err(), "{offset}");
        }
        assert_eq!(
            page(&QuestionAnswers::new(), 0).unwrap(),
            Default::default()
        );
    }

    #[test]
    fn a_read_pages_answers_without_changing_how_text_is_paged() {
        let reply = || {
            json!({"kind": "message_page", "text": "Why?", "next_offset": 4, "body_bytes": 9000,
                "question_answer": {"question": "asked", "answers": {"why": {"text": "x".repeat(5000)}}}})
        };
        let read = |arguments: Value, reply: Value| {
            paged("channel_read", arguments, |arguments| {
                assert!(arguments.get("answers_offset").is_none());
                Ok(ToolOutput::Json(reply))
            })
            .and_then(ToolOutput::into_json)
        };
        let first = read(json!({}), reply()).unwrap();
        assert_eq!(
            (&first["text"], &first["next_offset"]),
            (&json!("Why?"), &json!(4))
        );
        assert_eq!(first["question_answer"]["next_answers_offset"], 4096);
        let rest = read(json!({"answers_offset": 4096}), reply()).unwrap();
        assert!(rest.get("text").is_none() && rest.get("next_offset").is_none());
        let answer = &rest["question_answer"];
        assert_eq!(answer["answers"]["why"]["text"], "x".repeat(904));
        assert!(answer["next_answers_offset"].is_null());

        let plain = json!({"kind": "message_page", "text": "Hi"});
        assert_eq!(read(json!({}), plain.clone()).unwrap(), plain);
        for arguments in [
            json!({"answers_offset": 0}),
            json!({"answers_offset": -1}),
            json!({"answers_offset": null}),
            json!({"answers_offset": 1, "offset": 0}),
        ] {
            assert!(read(arguments, plain.clone()).is_err());
        }
    }
}
