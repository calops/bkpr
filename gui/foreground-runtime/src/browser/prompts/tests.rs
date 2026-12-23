use super::*;
use crate::browser::reconnect::tests::{browser, workspace_visit};
use bkpr_protocol::{
    channels::{ChannelId, ChannelMentionBinding, Participant, ParticipantId, ParticipantKind},
    roles::{JoinApproval, RoleApproval, RoleRequestId, WorkspaceRole},
};
use slint::{
    ComponentHandle,
    platform::{Key, WindowEvent, update_timers_and_animations},
};
use std::cell::RefCell;

fn target(owner: &PaneBrowser) -> Target {
    let (host, endpoint, _) = workspace_visit(owner);
    let session = owner.remotes.borrow().get(&host).unwrap().sessions[0].clone();
    Target {
        host: host.to_string(),
        endpoint,
        session,
        eligibility: Arc::new(AtomicBool::new(true)),
    }
}

#[test]
fn focus_loss_and_pause_revoke_cached_worker_consent_synchronously() {
    let owner = browser();
    let original = target(&owner);
    for pause in [false, true] {
        owner.set_terminal_foreground(true);
        let target = Target {
            eligibility: Arc::new(AtomicBool::new(true)),
            ..original.clone()
        };
        let cached_access = ConsentAccess::new(target.eligibility.clone());
        let (desired, _worker) = watch::channel(vec![target]);
        owner.prompts.borrow_mut().desired = Some(desired);
        if pause {
            owner.pause_focus();
        } else {
            owner.set_terminal_foreground(false);
        }
        assert!(!cached_access.is_current());
    }
}

#[test]
fn held_dismissal_cannot_transfer_to_a_replacement_consent() {
    let owner = browser();
    let view = &owner.view;
    view.set_manual_connection(true);
    view.set_platform_back(true);
    view.window().set_size(slint::PhysicalSize::new(430, 840));
    view.show().unwrap();
    let decisions = Rc::new(RefCell::new(Vec::new()));
    let captured = decisions.clone();
    let weak = view.as_weak();
    view.on_decide_backend_prompt(move |approve| {
        captured.borrow_mut().push((
            weak.upgrade().unwrap().get_backend_prompt_key().to_string(),
            approve,
        ));
    });
    view.set_backend_prompt_key("A".into());
    view.set_backend_prompt_open(true);
    update_timers_and_animations();
    view.invoke_back_started(0);
    view.invoke_back_progressed(0.5);
    view.set_backend_prompt_key("B".into());
    update_timers_and_animations();
    view.invoke_back_invoked();
    assert!(decisions.borrow().is_empty());
    view.invoke_back_started(0);
    view.invoke_back_progressed(0.5);
    view.invoke_back_invoked();
    assert_eq!(&*decisions.borrow(), &[("B".to_owned(), false)]);

    view.set_backend_prompt_open(false);
    update_timers_and_animations();
    view.set_backend_prompt_key("C".into());
    view.set_backend_prompt_open(true);
    update_timers_and_animations();
    view.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    view.set_backend_prompt_key("D".into());
    update_timers_and_animations();
    view.window().dispatch_event(WindowEvent::KeyPressRepeated {
        text: Key::Escape.into(),
    });
    assert_eq!(
        &*decisions.borrow(),
        &[("B".to_owned(), false), ("C".to_owned(), false)]
    );
    view.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    view.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    assert_eq!(
        &*decisions.borrow(),
        &[
            ("B".to_owned(), false),
            ("C".to_owned(), false),
            ("D".to_owned(), false)
        ]
    );

    view.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    view.set_platform_back(false);
    view.set_backend_prompt_key("E".into());
    update_timers_and_animations();
    view.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Back.into(),
    });
    view.set_backend_prompt_key("F".into());
    update_timers_and_animations();
    view.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Back.into(),
    });
    assert_eq!(decisions.borrow().len(), 3);
    view.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Back.into(),
    });
    view.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Back.into(),
    });
    assert_eq!(decisions.borrow().last(), Some(&("F".to_owned(), false)));
}

fn source(owner: &PaneBrowser) -> (Arc<Source>, mpsc::Receiver<Decision>) {
    let target = target(owner);
    owner
        .remotes
        .borrow_mut()
        .selected_mut()
        .unwrap()
        .set_attached(0, true);
    owner.terminal_foreground.set(true);
    owner.prompts.borrow_mut().desired = Some(watch::channel(vec![target.clone()]).0);
    let (decisions, inbox) = mpsc::channel(1);
    let source = Arc::new(Source {
        access: ConsentAccess::new(target.eligibility.clone()),
        target,
        generation: 1,
        decisions,
    });
    (source, inbox)
}

fn role() -> RoleApproval {
    RoleApproval {
        id: RoleRequestId("request".into()),
        decision_generation: 1,
        workspace_id: "workspace".into(),
        workspace_name: "Workspace".into(),
        role: WorkspaceRole::Coordinator,
        requester: ChannelMentionBinding {
            participant_id: ParticipantId("agent".into()),
            launch_id: "launch".into(),
            binding_generation: 1,
        },
        participant: Participant {
            id: ParticipantId("agent".into()),
            kind: ParticipantKind::Agent,
            display_name: "Requester".into(),
        },
        prior_holder: None,
        expires_at_ms: u64::MAX,
    }
}

#[test]
fn a_role_prompt_does_not_inherit_clipboard_failure_text() {
    let owner = browser();
    let (source, _inbox) = source(&owner);
    owner
        .view
        .set_backend_prompt_error("Earlier clipboard operation is still busy".into());
    owner.prompt_event(Event::Snapshot {
        source,
        approvals: vec![Approval::Role(role())],
    });
    assert!(owner.view.get_backend_prompt_open());
    assert!(owner.view.get_backend_prompt_error().is_empty());
}

#[test]
fn back_dismisses_only_the_displayed_join_without_sending_a_denial() {
    let owner = browser();
    let (source, mut inbox) = source(&owner);
    let view = &owner.view;
    view.set_manual_connection(true);
    view.set_platform_back(true);
    view.window().set_size(slint::PhysicalSize::new(430, 840));
    view.show().unwrap();
    update_timers_and_animations();
    let show = |decision_generation| {
        let agent = role();
        let join = JoinApproval {
            id: RoleRequestId("join".into()),
            decision_generation,
            workspace_id: agent.workspace_id,
            workspace_name: agent.workspace_name,
            channel_id: ChannelId("channel".into()),
            channel_name: "##orchard".into(),
            requester: agent.requester,
            participant: agent.participant,
            reason: Some("Follow fixture history".into()),
            expires_at_ms: u64::MAX,
        };
        owner.prompt_event(Event::Snapshot {
            source: source.clone(),
            approvals: vec![Approval::Join(join)],
        });
        update_timers_and_animations();
    };

    view.invoke_back_started(0);
    show(1);
    view.invoke_back_invoked();
    assert!(view.get_backend_prompt_open());

    view.invoke_back_started(0);
    view.invoke_back_invoked();
    assert!(!view.get_backend_prompt_open());
    show(1);
    assert!(!view.get_backend_prompt_open());
    show(2);
    assert!(view.get_backend_prompt_open());
    view.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    assert!(!view.get_backend_prompt_open());
    assert!(matches!(
        inbox.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}
