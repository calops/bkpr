//! Deterministic offline data for tests, named snapshot scenes and the offline demo.
//!
//! These values use the transport's own types, so every screen renders exactly the shapes the
//! live transport produces. Nothing here is presented as live data: the views label the demo.

use crate::hosts::HostEntry;
use bkpr_foreground_transport::{
    AnsweredQuestion, AttachmentDescriptor, AttachmentId, AuthorIdentity, ChannelEntry, ChannelId,
    ChannelResolvedMentionSpan, ChannelRosterEntry, HostProfile, MessageAttachment, MessageEntry,
    MessagePresentation, MessageRecipient, PaneCatalog, PaneEntry, PaneRepository, PostIntent,
    Question, QuestionAnswer, QuestionAnswers, QuestionForm, QuestionKind, QuestionOption,
    QuestionState, SessionEntry, SessionInfo, Size, WorkspaceEntry,
};
use bkpr_protocol::channels::{
    AttachmentFile, AttachmentMediaType, ChannelAttachmentSpan, ChannelMentionBinding, MessageId,
    Participant, ParticipantId, ParticipantKind,
};
use bkpr_protocol::roles::{RoleAttribution, RoleGrantId, WorkspaceRole};
use bkpr_protocol::usage::{
    AccountUsage, UsageAccount, UsageDetail, UsageGroupKind, UsageObservation, UsageProvider,
    UsageReport, UsageReportRef, UsageSource, UsageSummary, UsageUnit, UsageView, UsageWindow,
    UsageWindowRef,
};
use bkpr_protocol::{Cell, ColorSource, Cursor, CursorShape, Frame, Row, Style};
use bkpr_protocol::{HarnessKind, HarnessModel, HarnessModelKind};
use std::sync::Arc;

/// Default terminal foreground of the fixture frame.
pub const FOREGROUND: [u8; 3] = [0xd8, 0xde, 0xe9];
/// Default terminal background of the fixture frame.
pub const BACKGROUND: [u8; 3] = [0x1b, 0x1f, 0x27];
const GREEN: [u8; 3] = [0xa3, 0xbe, 0x8c];
const BLUE: [u8; 3] = [0x81, 0xa1, 0xc1];
const YELLOW: [u8; 3] = [0xeb, 0xcb, 0x8b];

fn style(foreground: [u8; 3]) -> Style {
    Style {
        foreground,
        background: BACKGROUND,
        underline_color: foreground,
        foreground_source: ColorSource::Default,
        background_source: ColorSource::Default,
        underline_source: ColorSource::Default,
        bold: false,
        italic: false,
        faint: false,
        blink: false,
        inverse: false,
        invisible: false,
        strikethrough: false,
        overline: false,
        underline: 0,
    }
}

/// One default-styled cell of the given display width.
pub fn cell(text: &str, width: u8) -> Cell {
    Cell {
        text: text.into(),
        width,
        style: style(FOREGROUND),
        hyperlink: None,
    }
}

/// A default-styled row holding `text`, padded with blanks to `cols` columns.
pub fn text_row(text: &str, cols: u16) -> Row {
    let mut cells: Vec<Cell> = text.chars().map(|c| cell(&c.to_string(), 1)).collect();
    cells.resize_with(usize::from(cols), || cell(" ", 1));
    Row { cells }
}

fn recolor(row: &mut Row, range: std::ops::Range<usize>, apply: impl Fn(&mut Style)) {
    for cell in &mut row.cells[range] {
        apply(&mut cell.style);
    }
}

/// A small shell session with colored output, an inverse status line and a visible cursor.
pub fn terminal_frame() -> Frame {
    const COLS: u16 = 48;
    let lines = [
        "$ cargo test -p bkpr-mobile-rune",
        "   Compiling bkpr-mobile-rune v0.1.0",
        " main  rune-mobile  3 panes  12:04 ",
        "running 9 tests",
        "test model::tests::open_pane ... ok",
        "test terminal::tests::wide_cells ... ok",
        "",
        "test result: ok. 9 passed; 0 failed",
        "$ ",
    ];
    let mut rows: Vec<Row> = lines.iter().map(|line| text_row(line, COLS)).collect();
    recolor(&mut rows[0], 0..1, |style| style.foreground = GREEN);
    recolor(&mut rows[1], 3..12, |style| {
        style.foreground = GREEN;
        style.bold = true;
    });
    recolor(&mut rows[2], 0..36, |style| style.inverse = true);
    recolor(&mut rows[2], 0..6, |style| style.foreground = BLUE);
    recolor(&mut rows[4], 32..34, |style| style.foreground = GREEN);
    recolor(&mut rows[5], 38..40, |style| style.foreground = GREEN);
    recolor(&mut rows[7], 13..15, |style| {
        style.foreground = GREEN;
        style.bold = true;
    });
    recolor(&mut rows[7], 17..25, |style| style.foreground = YELLOW);
    rows[6].cells[0] = cell("界", 2);
    rows[6].cells[1] = cell("", 0);
    rows[6].cells[3] = cell("→", 1);
    rows[6].cells[5] = cell("é", 1);
    Frame {
        size: Size {
            cols: COLS,
            rows: rows.len() as u16,
            cell_width: 9,
            cell_height: 18,
        },
        rows,
        cursor: Cursor {
            x: 2,
            y: 8,
            visible: true,
            blinking: false,
            shape: CursorShape::Block,
            color: None,
        },
        foreground: FOREGROUND,
        background: BACKGROUND,
        palette: Vec::new(),
        images: Vec::new(),
        placements: Vec::new(),
        alternate_screen: false,
        mouse_reporting: false,
        scrollback_total: 9,
        scrollback_offset: 0,
    }
}

/// Sessions as `list_existing_sessions` reports them.
pub fn sessions() -> Vec<SessionEntry> {
    vec![
        SessionEntry {
            name: "rune-mobile".into(),
            session_id: "4f1c0f4e-8f7a-4a43-9d0e-6d3f1c2b9a10".into(),
            running: true,
            daemon_id: Some("daemon-1".into()),
        },
        SessionEntry {
            name: "archive".into(),
            session_id: "8a2b6c1d-0e9f-4b3a-8c7d-5e6f7a8b9c0d".into(),
            running: false,
            daemon_id: None,
        },
    ]
}

/// The catalog of the first fixture session.
pub fn catalog() -> PaneCatalog {
    let repository = |branch: &str| {
        Some(PaneRepository {
            common_dir: "/home/demo/src/bkpr/.git".into(),
            name: "bkpr".into(),
            branch: Some(branch.into()),
        })
    };
    let pane = |id: &str, window: &str, title: &str| PaneEntry {
        window_id: format!("window-{window}"),
        window_name: window.into(),
        pane_id: id.into(),
        title: title.into(),
        harness: None,
        model: None,
        program_state: None,
        repository: None,
    };
    PaneCatalog {
        revision: 1,
        session: SessionInfo {
            name: "rune-mobile".into(),
            session_id: sessions()[0].session_id.clone(),
            daemon_id: "daemon-1".into(),
            session_instance_id: "instance-1".into(),
        },
        workspaces: vec![
            WorkspaceEntry {
                workspace_id: "workspace-rune".into(),
                workspace_name: "rune".into(),
                panes: vec![
                    PaneEntry {
                        repository: repository("rune-mobile"),
                        ..pane("pane-shell", "shell", "cargo test")
                    },
                    PaneEntry {
                        harness: Some(HarnessKind::Claude),
                        model: Some(selected_claude("claude-sonnet-4-6", "Sonnet 4.6")),
                        program_state: Some("blocked".into()),
                        repository: repository("rune-mobile"),
                        ..pane("pane-agent", "agent", "Port the Slint mobile flow")
                    },
                ],
            },
            WorkspaceEntry {
                workspace_id: "workspace-docs".into(),
                workspace_name: "docs".into(),
                panes: vec![pane("pane-docs", "editor", "nvim README.md")],
            },
        ],
    }
}

/// Further channels, for a list that is longer than the screen.
pub(crate) const MORE_CHANNELS: [&str; 14] = [
    "android",
    "builds",
    "design",
    "events",
    "review",
    "release",
    "desktop",
    "transport",
    "testing",
    "notes",
    "widgets",
    "docs",
    "metrics",
    "triage",
];

/// Channels of the first fixture workspace.
pub fn channels() -> Vec<ChannelEntry> {
    vec![
        ChannelEntry {
            workspace_id: "workspace-rune".into(),
            id: ChannelId("channel-team".into()),
            name: "#team".into(),
            direct: false,
            can_post: true,
            open_questions: None,
        },
        ChannelEntry {
            workspace_id: "workspace-rune".into(),
            id: ChannelId("channel-desk".into()),
            name: "#desk".into(),
            direct: false,
            can_post: true,
            open_questions: None,
        },
    ]
}

fn message(sequence: u64, author: &str, text: &str, intent: PostIntent) -> MessageEntry {
    MessageEntry {
        author: author.into(),
        text: text.into(),
        sequence,
        presentation: MessagePresentation {
            id: Some(MessageId(format!("message-{sequence}"))),
            posted_at_ms: Some(1_766_160_000_000 + sequence * 95_000),
            intent,
            ..MessagePresentation::default()
        },
        attachments: Vec::new(),
        attachment_spans: Vec::new(),
        mention_spans: Vec::new(),
        question_form: None,
        question_answer: None,
    }
}

/// A posted file of the fixture session.
pub fn attachment(id: &str, name: &str, mime: &str, byte_len: u32) -> MessageAttachment {
    MessageAttachment::from(AttachmentDescriptor {
        id: AttachmentId(id.into()),
        media_type: AttachmentMediaType::File,
        alt_text: None,
        byte_len,
        file: Some(AttachmentFile {
            session_id: sessions()[0].session_id.clone(),
            host_path: Default::default(),
            display_name: name.into(),
            mime_type: mime.into(),
            sha256: "0".repeat(64),
            download_only: false,
        }),
    })
}

/// Fixture attachment ID of the inline screenshot.
pub const SCREENSHOT: &str = "attachment-screenshot";

/// A retained transcript in ascending sequence order, exercising every chat presentation:
/// intents, reply/context/Coordinator tags, Markdown blocks, a table, an inline image and files.
pub fn messages() -> Vec<MessageEntry> {
    let mut report = message(
        2,
        "claude",
        "## Parity pass\n\nThe pane grid renders **one shared row** per canonical row; unchanged rows keep their shaping.\n\n| Surface | Slint | Rune |\n| --- | :---: | ---: |\n| Glass pills | blur 8 | blur 8 |\n| Terminal | scenes | scenes |\n\n> Blur cost is measured in the report.\n\n```rust\nlet glass = BackdropBlur::new(8.0);\n```\n\nSee [the plan](https://example.org/plan) and the screenshot [Image 1]:\n\n![Home screen](attachment:attachment-screenshot)",
        PostIntent::Report,
    );
    let marker = report.text.rfind("[Image 1]").expect("marker") as u32;
    report.attachments = vec![
        attachment(SCREENSHOT, "home.png", "image/png", 182_344),
        attachment("attachment-log", "frame-times.csv", "text/csv", 8_412),
    ];
    report.attachments[0].description = Some("Home screen in dark mode".into());
    report.attachment_spans = vec![ChannelAttachmentSpan {
        start: marker,
        end: marker + "[Image 1]".len() as u32,
        attachment_id: AttachmentId(SCREENSHOT.into()),
    }];
    report.presentation.coordinator = true;
    report.presentation.author_identity = Some(AuthorIdentity {
        id: ParticipantId("demo-claude".into()),
        kind: ParticipantKind::Agent,
        harness: Some(HarnessKind::Claude),
        model: None,
    });
    let mut question = message(
        3,
        "claude",
        "Should input stay behind an explicit grant? ~~Typing~~ goes through `PaneInput`.",
        PostIntent::Question,
    );
    question.presentation.reply_to = Some(MessageId("message-1".into()));
    question.presentation.has_source = true;
    question.presentation.author_identity = report.presentation.author_identity.clone();
    let mut user = message(
        1,
        "you",
        "Can the Rune client match the Slint mobile design?",
        PostIntent::Note,
    );
    user.presentation.author_identity = Some(demo_user());
    vec![user, report, question]
}

fn demo_user() -> AuthorIdentity {
    AuthorIdentity {
        id: ParticipantId("demo-user".into()),
        kind: ParticipantKind::User,
        harness: None,
        model: None,
    }
}

fn selected_claude(id: &str, label: &str) -> Arc<HarnessModel> {
    Arc::new(HarnessModel {
        kind: HarnessModelKind::Selected,
        id: id.into(),
        provider: Some("anthropic".into()),
        label: Some(label.into()),
    })
}

fn last_used_gpt() -> Arc<HarnessModel> {
    Arc::new(HarnessModel {
        kind: HarnessModelKind::LastUsed,
        id: "gpt-5.4".into(),
        provider: Some("openai".into()),
        label: None,
    })
}

/// An unlabeled model with a native ID at the protocol's byte limit.
#[cfg(test)]
pub(crate) fn long_model_id() -> Arc<HarnessModel> {
    Arc::new(HarnessModel {
        kind: HarnessModelKind::Selected,
        id: "model-id".repeat(32),
        provider: None,
        label: None,
    })
}

/// Short, attachment-free chat for comparing the transcript in both appearances.
pub(crate) fn editorial_messages() -> Vec<MessageEntry> {
    use HarnessKind::{Claude, Codex, Omp};
    let entries = [
        (
            "You",
            "demo-user",
            None,
            false,
            "Can we make reconnect quieter? Keep my draft if the link drops.",
        ),
        (
            "Mira",
            "agent-5",
            Some(Claude),
            false,
            "I’ll test losing the connection before Send. The draft should stay in the composer.",
        ),
        (
            "Mira",
            "agent-5",
            Some(Claude),
            false,
            "And no automatic resend.",
        ),
        (
            "Ren",
            "agent-2",
            Some(Codex),
            false,
            "I’ll check what happens if the link drops right after Send.",
        ),
        (
            "Sam",
            "agent-3",
            Some(Omp),
            true,
            "@Mira cover the draft. @Ren check the send receipt. Keep the two cases separate.",
        ),
        (
            "You",
            "demo-user",
            None,
            false,
            "Yes. If delivery is unknown, say so.",
        ),
    ];
    entries
        .into_iter()
        .enumerate()
        .map(|(i, (name, id, harness, coordinator, body))| {
            let index = i as u64;
            let mut entry = message(index + 1, name, body, PostIntent::Note);
            entry.presentation.posted_at_ms = Some(1_766_163_660_000 + index * 60_000);
            entry.presentation.author_identity = Some(if harness.is_some() {
                AuthorIdentity {
                    id: ParticipantId(id.into()),
                    kind: ParticipantKind::Agent,
                    harness,
                    model: match id {
                        "agent-5" => Some(selected_claude("claude-sonnet-4-6", "Sonnet 4.6")),
                        "agent-2" | "agent-3" => Some(last_used_gpt()),
                        _ => None,
                    },
                }
            } else {
                demo_user()
            });
            entry.presentation.coordinator = coordinator;
            entry.mention_spans = (editorial_members().into_iter())
                .filter_map(|member| {
                    let name = format!("@{}", member.participant.display_name);
                    let start = body.find(&name)?;
                    Some(ChannelResolvedMentionSpan {
                        start: start as u32,
                        end: (start + name.len()) as u32,
                        participant: member.participant,
                    })
                })
                .collect();
            entry.mention_spans.sort_by_key(|span| span.start);
            entry
        })
        .collect()
}

/// A question of a fixture form, which takes other words too unless `kind` is text.
pub(crate) fn question(id: &str, ask: &str, kind: QuestionKind, options: &[&str]) -> Question {
    Question {
        id: id.into(),
        ask: ask.into(),
        kind,
        options: (options.iter())
            .map(|label| QuestionOption {
                label: (*label).into(),
                detail: None,
            })
            .collect(),
        other: kind != QuestionKind::Text,
        optional: false,
    }
}

/// An agent's post that asks `questions` after `intro`, as a host delivers it.
pub(crate) fn asking(
    sequence: u64,
    (name, id, harness): (&str, &str, HarnessKind),
    intro: &str,
    questions: Vec<Question>,
) -> MessageEntry {
    let lead = if intro.is_empty() {
        String::new()
    } else {
        format!("{intro}\n\n")
    };
    let asked: Vec<_> = (questions.iter())
        .map(|question| format!("**{}**", question.ask))
        .collect();
    let mut post = message(
        sequence,
        name,
        &format!("{lead}{}", asked.join("\n\n")),
        PostIntent::Question,
    );
    post.presentation.posted_at_ms = Some(QUESTIONS_AT + sequence * 60_000);
    post.presentation.author_identity = Some(AuthorIdentity {
        id: ParticipantId(id.into()),
        kind: ParticipantKind::Agent,
        harness: Some(harness),
        model: Some(if harness == HarnessKind::Claude {
            selected_claude("claude-sonnet-4-6", "Sonnet 4.6")
        } else {
            last_used_gpt()
        }),
    });
    post.question_form = Some(Box::new(QuestionForm {
        questions,
        fallback_start: lead.len() as u32,
        state: QuestionState::Open,
        revision: sequence,
        author_departed: false,
    }));
    post
}

/// When the posts of the question scenes begin.
const QUESTIONS_AT: u64 = 1_766_163_660_000;
/// The agents of the question scenes.
pub(crate) const MIRA: (&str, &str, HarnessKind) = ("Mira", "agent-5", HarnessKind::Claude);
const REN: (&str, &str, HarnessKind) = ("Ren", "agent-2", HarnessKind::Codex);

/// The form that the answer of [`settled_questions`] belongs to, still open.
pub(crate) fn banner_form(sequence: u64) -> MessageEntry {
    let mut place = question(
        "place",
        "Where should it go?",
        QuestionKind::One,
        &["Above the composer", "Under the header"],
    );
    place.options[0].detail = Some("Stays close to the draft".into());
    let when = question(
        "when",
        "When should it show?",
        QuestionKind::Many,
        &["Link dropped", "Delivery unknown", "Slow connection"],
    );
    asking(
        sequence,
        MIRA,
        "Two things before I start on the reconnect banner.",
        vec![place, when],
    )
}

/// The user's answer to [`banner_form`].
pub(crate) fn banner_answers() -> QuestionAnswers {
    let given = |selected: &[&str], other: Option<&str>| QuestionAnswer {
        selected: selected.iter().map(|label| (*label).into()).collect(),
        other: other.map(Into::into),
        text: None,
    };
    QuestionAnswers::from([
        ("place".into(), given(&["Above the composer"], None)),
        (
            "when".into(),
            given(
                &["Link dropped", "Delivery unknown"],
                Some("Host restarting"),
            ),
        ),
    ])
}

/// The user's post that answers the form of `asked` with `answers`.
pub(crate) fn answering(
    sequence: u64,
    asked: &MessageEntry,
    answers: QuestionAnswers,
) -> MessageEntry {
    let mut post = message(
        sequence,
        "You",
        "**Where should it go?**\n\nAbove the composer",
        PostIntent::Note,
    );
    let question = asked.presentation.id.clone().expect("fixture ID");
    post.presentation.posted_at_ms = Some(QUESTIONS_AT + sequence * 60_000);
    post.presentation.author_identity = Some(demo_user());
    post.presentation.reply_to = Some(question.clone());
    post.question_answer = Some(Box::new(AnsweredQuestion {
        question,
        question_sequence: asked.sequence,
        asker: Participant {
            id: asked
                .presentation
                .author_identity
                .as_ref()
                .expect("author")
                .id
                .clone(),
            kind: ParticipantKind::Agent,
            display_name: asked.author.clone(),
        },
        answers,
    }));
    post
}

/// Forms waiting for the user: choices, words and a yes or no whose agent has left.
pub(crate) fn open_questions() -> Vec<MessageEntry> {
    let mut words = question(
        "note",
        "What should the release note say?",
        QuestionKind::Text,
        &[],
    );
    words.optional = true;
    let mut left = asking(
        3,
        MIRA,
        "",
        vec![question(
            "logs",
            "Keep the debug logs?",
            QuestionKind::YesNo,
            &[],
        )],
    );
    left.question_form.as_mut().expect("form").author_departed = true;
    vec![banner_form(1), asking(2, REN, "", vec![words]), left]
}

/// Forms in every settled state, the answer to one, and an open one.
pub(crate) fn settled_questions() -> Vec<MessageEntry> {
    let yes_no = |sequence, intro, ask| {
        asking(
            sequence,
            REN,
            intro,
            vec![question("ask", ask, QuestionKind::YesNo, &[])],
        )
    };
    let settle = |post: &mut MessageEntry, state| {
        post.question_form.as_mut().expect("form").state = state;
    };
    let mut answered = banner_form(1);
    let answer = answering(2, &answered, banner_answers());
    settle(
        &mut answered,
        QuestionState::Answered {
            answer_id: MessageId("message-2".into()),
            at_ms: QUESTIONS_AT + 2 * 60_000,
            answers: banner_answers(),
        },
    );
    let mut dismissed = yes_no(3, "", "Should I add a sound?");
    settle(
        &mut dismissed,
        QuestionState::Dismissed {
            at_ms: QUESTIONS_AT + 4 * 60_000,
        },
    );
    let mut withdrawn = yes_no(4, "", "Can I restart the host?");
    settle(
        &mut withdrawn,
        QuestionState::Withdrawn {
            at_ms: QUESTIONS_AT + 5 * 60_000,
            reason: Some("It restarted by itself.".into()),
        },
    );
    let open = yes_no(
        5,
        "The tests pass on both clients.",
        "Remove the old banner now?",
    );
    vec![answered, answer, dismissed, withdrawn, open]
}

/// Recipient cases: an addressed event, a regular addressed post, and an event with no targets.
pub fn recipient_messages() -> Vec<MessageEntry> {
    let event = |sequence, body| {
        let mut post = message(sequence, "Bkpr", body, PostIntent::Note);
        post.presentation.author_identity = Some(AuthorIdentity {
            id: ParticipantId("demo-bkpr".into()),
            kind: ParticipantKind::System,
            harness: None,
            model: None,
        });
        post
    };
    let mut addressed = event(1, "The Linux build failed.");
    addressed.presentation.recipients = vec![
        MessageRecipient {
            id: ParticipantId("demo-mira".into()),
            name_at_commit: None,
            coordinator: false,
        },
        MessageRecipient {
            id: ParticipantId("retired-5fd968f3".into()),
            name_at_commit: None,
            coordinator: false,
        },
    ];
    let mut user = message(
        2,
        "You",
        "Can you check the test log?",
        PostIntent::Question,
    );
    user.presentation.author_identity = Some(demo_user());
    user.presentation.recipients.push(MessageRecipient {
        id: ParticipantId("demo-sam".into()),
        name_at_commit: Some("Sam".into()),
        coordinator: true,
    });
    vec![addressed, user, event(3, "The release build passed.")]
}

/// A channel member, with the binding an agent is mentioned with.
pub(crate) fn member(
    id: &str,
    name: &str,
    kind: ParticipantKind,
    role: Option<WorkspaceRole>,
) -> ChannelRosterEntry {
    let id = ParticipantId(id.into());
    ChannelRosterEntry {
        binding: (kind == ParticipantKind::Agent).then(|| ChannelMentionBinding {
            participant_id: id.clone(),
            launch_id: format!("launch-{id}", id = id.as_ref()),
            binding_generation: 1,
        }),
        role: role.map(|role| RoleAttribution {
            role,
            grant_id: RoleGrantId("demo-grant".into()),
        }),
        participant: Participant {
            id,
            kind,
            display_name: name.into(),
        },
        model: None,
    }
}

/// The current demonstration roster, in ID order. The stamped name on the message in
/// [`recipient_messages`] predates Sam's rename.
pub fn members() -> Vec<ChannelRosterEntry> {
    use ParticipantKind::{Agent, User};
    vec![
        member(
            "demo-claude",
            "claude",
            Agent,
            Some(WorkspaceRole::Coordinator),
        ),
        member("demo-mira", "Mira (Build and Release)", Agent, None),
        member("demo-sam", "Samantha", Agent, None),
        member("demo-user", "You", User, None),
    ]
}

/// The authors of [`editorial_messages`], and an agent that can't be mentioned.
pub(crate) fn editorial_members() -> Vec<ChannelRosterEntry> {
    use ParticipantKind::{Agent, User};
    let mut away = member("agent-7", "Theo", Agent, None);
    away.binding = None;
    let mut ren = member("agent-2", "Ren", Agent, None);
    ren.model = Some(last_used_gpt());
    let mut sam = member("agent-3", "Sam", Agent, Some(WorkspaceRole::Coordinator));
    sam.model = Some(last_used_gpt());
    let mut mira = member("agent-5", "Mira", Agent, None);
    mira.model = Some(selected_claude("claude-opus-4-6", "Opus 4.6"));
    vec![ren, sam, mira, away, member("demo-user", "You", User, None)]
}

/// A small gradient thumbnail of the fixture screenshot, as tightly packed RGBA.
pub fn preview() -> (u32, u32, Vec<u8>) {
    let (width, height) = (96_u32, 160_u32);
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let band = y > 24 && y < 60 && x > 10 && x < 86;
            let shade = if band { 0x40 } else { 0x18 };
            rgba.extend_from_slice(&[shade, shade + (x / 3) as u8, 0x30 + (y / 4) as u8, 0xff]);
        }
    }
    (width, height, rgba)
}

/// One provider usage observation: a five-hour window at 62% and a weekly one at 18%.
pub fn usage(now_ms: u64) -> UsageView {
    let reference = UsageReportRef(0, 0);
    let window = |id: &str, label: &str, used: f64, hours: u64| UsageWindow {
        id: id.into(),
        label: label.into(),
        unit: UsageUnit::Fraction {},
        used: Some(used),
        remaining: None,
        limit: Some(1.0),
        resets_at_ms: Some(now_ms + hours * 1_800_000),
        duration_seconds: Some(hours * 3600),
        notes: Vec::new(),
        limited: Some(false),
        next_expiry_at_ms: None,
        observed_at_ms: Some(now_ms - 60_000),
    };
    UsageView {
        instance_id: "demo-usage".into(),
        revision: 1,
        sources: [Arc::new(UsageSource {
            launch_id: "demo-launch".into(),
            pane_id: "pane-agent".into(),
            harness: HarnessKind::Claude,
            observed_at_ms: now_ms - 60_000,
            live: true,
            report: UsageReport {
                sequence: 1,
                active: Vec::new(),
                version_requirement: None,
                accounts: vec![AccountUsage {
                    account: UsageAccount {
                        provider_id: "anthropic".into(),
                        provider_name: "Claude".into(),
                        account_id: Some("demo-account".into()),
                        account_label: Some("demo@example.org".into()),
                        local_id: None,
                    },
                    observed_at_ms: now_ms - 60_000,
                    observation: UsageObservation::Available {
                        source_at_ms: Some(now_ms - 60_000),
                        windows: vec![
                            window("five_hour", "5-hour", 0.62, 5),
                            window("weekly", "Weekly", 0.18, 168),
                        ],
                    },
                }],
            },
        })]
        .into(),
        accounts: vec![reference],
        focus: vec![vec![0]],
        providers: vec![UsageProvider {
            multiple_accounts: false,
            summary: vec![UsageSummary {
                kind: UsageGroupKind::Account,
                accounts: vec![0],
                reports: vec![reference],
                selected: reference,
                windows: vec![UsageWindowRef(reference, 0), UsageWindowRef(reference, 1)],
                agents: 1,
            }],
            details: vec![UsageDetail {
                accounts: vec![0],
                reports: vec![reference],
                agents: 1,
                oldest_at_ms: now_ms - 60_000,
            }],
        }],
    }
}

/// The offline demo's only host. Its pin is a fixture key that no server holds.
pub fn host() -> HostEntry {
    let profile = HostProfile::new(
        "demo.invalid:2222",
        "demo",
        "",
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIP35c+SPQXKga360JbmcPLQ/6jHe1f/VQY8uLonOcxWz",
    )
    .expect("valid fixture host");
    HostEntry {
        id: "demo".into(),
        profile,
        saved: None,
    }
}

/// What the daemon answers once it has stored `name` for the session `session_id`.
#[cfg(test)]
pub fn uploaded_file(
    session_id: &str,
    name: &str,
) -> bkpr_foreground_transport::AttachmentDescriptor {
    use bkpr_protocol::channels::{AttachmentDescriptor, AttachmentFile, AttachmentMediaType};
    AttachmentDescriptor {
        id: AttachmentId(format!("attachment-{name}")),
        media_type: AttachmentMediaType::File,
        alt_text: None,
        byte_len: 7,
        file: Some(AttachmentFile {
            session_id: session_id.into(),
            host_path: "/tmp/file".into(),
            display_name: name.into(),
            mime_type: "application/octet-stream".into(),
            sha256: "0".repeat(64),
            download_only: false,
        }),
    }
}
