use super::*;
use serde_json::json;

fn questions(value: serde_json::Value) -> Vec<Question> {
    serde_json::from_value(value).unwrap()
}

fn form(value: serde_json::Value) -> QuestionForm {
    QuestionForm {
        questions: questions(value),
        fallback_start: 0,
        state: QuestionState::Open,
        revision: 0,
        author_departed: false,
    }
}

fn answers(value: serde_json::Value) -> QuestionAnswers {
    serde_json::from_value(value).unwrap()
}

#[test]
fn fallback_follows_the_exact_author_text() {
    let questions = questions(json!([
        {"id": "place", "ask": "Where should it go?", "kind": "one", "options": [
            {"label": "Above the composer", "detail": "Stays close to the draft"},
            {"label": "Under the header"}
        ]},
        {"id": "go", "ask": "Start now?", "kind": "yes_no", "other": false},
        {"id": "why", "ask": "Why?", "kind": "text", "optional": true}
    ]));
    let (body, start) = Question::append_markdown(&questions, "Deux détails.").unwrap();
    assert_eq!(&body[..start as usize], "Deux détails.");
    assert_eq!(
        &body[start as usize..],
        "\n\n**Where should it go?** (pick one)\n\n\
         1. Above the composer: Stays close to the draft\n\
         2. Under the header\n\
         3. Something else\n\n\
         **Start now?** (yes or no)\n\n1. Yes\n2. No\n\n\
         **Why?** (write an answer, optional)\n\n\
         _Reply to this message to answer._"
    );
    let (body, start) = Question::append_markdown(&questions, "").unwrap();
    assert_eq!(start, 0);
    assert!(body.starts_with("**Where"));
}

#[test]
fn agent_strings_cannot_add_markup() {
    for (plain, escaped) in [
        ("a*b_c`d", r"a\*b\_c\`d"),
        ("[x](http://e)", r"\[x\](http://e)"),
        ("<!-- hidden", r"\<!-- hidden"),
        ("&amp; \\", r"\&amp; \\"),
        ("- nested", r"\- nested"),
        ("1. nested", r"1\. nested"),
        ("12) nested", r"12\) nested"),
        ("# title", r"\# title"),
        ("v1.2 - done", "v1.2 - done"),
    ] {
        assert_eq!(Escaped(plain).to_string(), escaped);
    }
}

#[test]
fn malformed_forms_are_refused() {
    let option = json!({"label": "A"});
    let text = |id: usize| json!({"id": id.to_string(), "ask": "Q", "kind": "text"});
    for invalid in [
        json!([]),
        json!((0..=MAX_QUESTIONS).map(text).collect::<Vec<_>>()),
        json!([text(1), text(1)]),
        json!([{"id": "", "ask": "Q", "kind": "text"}]),
        json!([{"id": "q", "ask": " ", "kind": "text"}]),
        json!([{"id": "q", "ask": "two\nlines", "kind": "text"}]),
        json!([{"id": "q", "ask": "Q", "kind": "text", "other": false}]),
        json!([{"id": "q", "ask": "Q", "kind": "text", "options": [option]}]),
        json!([{"id": "q", "ask": "Q", "kind": "yes_no", "options": [option]}]),
        json!([{"id": "q", "ask": "Q", "kind": "one"}]),
        json!([{"id": "q", "ask": "Q", "kind": "many", "options": [option, option]}]),
        json!([{"id": "q", "ask": "Q", "kind": "one", "options":
            (0..=MAX_QUESTION_OPTIONS).map(|n| json!({"label": n.to_string()})).collect::<Vec<_>>()
        }]),
    ] {
        assert!(
            Question::validate_all(&questions(invalid.clone())).is_err(),
            "{invalid}"
        );
    }
    let long = json!([{"id": "q", "ask": "x".repeat(MAX_POST_BYTES), "kind": "text"}]);
    assert!(Question::append_markdown(&questions(long), "").is_err());
}

#[test]
fn answers_must_fit_their_questions() {
    let form = form(json!([
        {"id": "one", "ask": "One", "kind": "one", "options": [{"label": "A"}, {"label": "B"}]},
        {"id": "strict", "ask": "Strict", "kind": "yes_no", "other": false, "optional": true},
        {"id": "many", "ask": "Many", "kind": "many", "optional": true,
            "options": [{"label": "C"}, {"label": "D"}]},
        {"id": "text", "ask": "Text", "kind": "text", "optional": true}
    ]));
    for valid in [
        json!({"one": {"selected": ["A"]}}),
        json!({"one": {"other": "neither"}}),
        json!({"one": {"selected": ["B"]}, "strict": {"selected": ["No"]},
            "many": {"selected": ["C", "D"], "other": "E"}, "text": {"text": "two\nlines"}}),
    ] {
        form.validate_answers(&answers(valid)).unwrap();
    }
    for missing in [json!({}), json!({"text": {"text": "x"}})] {
        assert_eq!(
            form.validate_answers(&answers(missing)),
            Err(AnswerError::Incomplete)
        );
    }
    for invalid in [
        json!({"one": {}}),
        json!({"one": {"selected": ["A", "B"]}}),
        json!({"one": {"selected": ["A"], "other": "x"}}),
        json!({"one": {"selected": ["C"]}}),
        json!({"one": {"text": "x"}}),
        json!({"one": {"other": "  "}}),
        json!({"one": {"selected": ["A"]}, "strict": {"other": "maybe"}}),
        json!({"one": {"selected": ["A"]}, "many": {"selected": ["C", "C"]}}),
        json!({"one": {"selected": ["A"]}, "text": {"other": "x"}}),
        json!({"one": {"selected": ["A"]}, "unknown": {"text": "x"}}),
    ] {
        assert!(
            matches!(
                form.validate_answers(&answers(invalid.clone())),
                Err(AnswerError::Invalid(_))
            ),
            "{invalid}"
        );
    }
}

#[test]
fn answer_markdown_keeps_user_text_inside_its_question() {
    let form = form(json!([
        {"id": "when", "ask": "When?", "kind": "many", "options": [{"label": "Link *lost*"}]},
        {"id": "note", "ask": "Note", "kind": "text"},
        {"id": "skip", "ask": "Skip", "kind": "text", "optional": true}
    ]));
    let body = form
        .answer_markdown(&answers(json!({
            "when": {"selected": ["Link *lost*"], "other": "Restart"},
            "note": {"text": "first\n\n# second"}
        })))
        .unwrap();
    assert_eq!(
        body,
        "**When?**\n\n- Link \\*lost\\*\n\n> Restart\n\n\
         **Note**\n\n> first\n> \n> # second\n\n**Skip**\n\n_No answer_"
    );
}

#[test]
fn answer_limit_applies_to_the_final_post() {
    let form = form(json!([{"id": "q", "ask": "Q", "kind": "text"}]));
    let answer = |text: String| answers(json!({"q": {"text": text}}));
    // Each line gains a quote marker, so a text within the limit can still be too long.
    let lines = "a\n".repeat(MAX_POST_BYTES / 3);
    assert!(lines.len() < MAX_POST_BYTES);
    for long in [lines, "a".repeat(MAX_POST_BYTES + 1)] {
        assert_eq!(
            form.validate_answers(&answer(long)),
            Err(AnswerError::TooLong)
        );
    }
    form.validate_answers(&answer("a".repeat(MAX_POST_BYTES - 64)))
        .unwrap();
}

#[test]
fn open_count_must_fit_the_channel() {
    let open = |count, oldest_sequence| OpenQuestions {
        count,
        oldest: MessageId("question".into()),
        oldest_sequence,
        needs_attention: true,
    };
    open(3, 7).validate(9).unwrap();
    for invalid in [open(0, 7), open(1, 0), open(1, 10), open(4, 7)] {
        assert!(invalid.validate(9).is_err());
    }
}

#[test]
fn dismissal_rejects_unknown_arguments() {
    assert!(serde_json::from_value::<QuestionAction>(json!({"kind": "dismiss"})).is_ok());
    assert!(
        serde_json::from_value::<QuestionAction>(json!({"kind": "dismiss", "answers": {}}))
            .is_err()
    );
}

#[test]
fn labels_are_visible_and_read_in_the_order_they_are_stored() {
    let with_label = |label: &str| {
        Question::validate_all(&questions(json!([
            {"id": "q", "ask": "Q", "kind": "one", "options": [{"label": label}]}
        ])))
    };
    for valid in [
        "é",
        "e\u{301}",
        "שלום",
        "\u{200f}مرحبا",
        "می\u{200c}خواهم",
        "क्\u{200d}ष",
        "👩\u{200d}💻",
        "❤\u{fe0f}",
        "🏴\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
        "東京",
        "→",
    ] {
        with_label(valid).unwrap_or_else(|error| panic!("{valid:?}: {error}"));
    }
    for invalid in [
        "\u{200b}",
        "\u{200d}\u{fe0f}",
        "\u{3164}",
        "\u{2060}\u{feff}",
        "\u{2800}",
        "safe\u{202e}txt",
        "\u{202a}a\u{202c}",
        "a\u{2066}b\u{2069}",
    ] {
        assert!(with_label(invalid).is_err(), "{invalid:?}");
    }
}

#[test]
fn a_withdrawal_reason_is_short() {
    let withdraw = |bytes| {
        QuestionAction::Withdraw {
            reason: Some("x".repeat(bytes)),
        }
        .validate()
    };
    withdraw(MAX_QUESTION_REASON_BYTES).unwrap();
    assert!(withdraw(MAX_QUESTION_REASON_BYTES + 1).is_err());
}
