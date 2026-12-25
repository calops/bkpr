#![cfg(target_os = "linux")]

mod fixture {
    include!(concat!(env!("OUT_DIR"), "/chat-link-fixture.rs"));

    use bkpr_mobile_preview::{
        AttachmentCaption, ChatAttachment as PreviewAttachment, ChatBlock as PreviewBlock,
        ChatBlockKind as PreviewBlockKind, ChatTableAlignment as PreviewAlignment,
        ChatTableRow as PreviewRow, chat_markdown, chat_markdown_with_attachments,
    };
    use slint::platform::{
        Platform, PointerEventButton, WindowAdapter, WindowEvent, set_platform,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use slint::{LogicalPosition, Model as _, ModelRc, PhysicalSize, Rgb8Pixel, VecModel};
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Surface(Rc<MinimalSoftwareWindow>);

    impl Platform for Surface {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
        fn click_interval(&self) -> std::time::Duration {
            std::time::Duration::ZERO
        }
    }

    fn table_rows(rows: &ModelRc<PreviewRow>) -> ModelRc<ChatTableRow> {
        ModelRc::new(VecModel::from(
            (0..rows.row_count())
                .map(|row_index| {
                    let row: PreviewRow = rows.row_data(row_index).unwrap();
                    let cells = (0..row.cells.row_count())
                        .map(|cell_index| {
                            let cell = row.cells.row_data(cell_index).unwrap();
                            ChatTableCell {
                                text: cell.text,
                                alignment: match cell.alignment {
                                    PreviewAlignment::Left => ChatTableAlignment::Left,
                                    PreviewAlignment::Center => ChatTableAlignment::Center,
                                    PreviewAlignment::Right => ChatTableAlignment::Right,
                                },
                            }
                        })
                        .collect::<Vec<_>>();
                    ChatTableRow {
                        cells: ModelRc::new(VecModel::from(cells)),
                    }
                })
                .collect::<Vec<_>>(),
        ))
    }

    fn block(block: PreviewBlock) -> ChatBlock {
        ChatBlock {
            text: block.text,
            kind: match block.kind {
                PreviewBlockKind::Prose => ChatBlockKind::Prose,
                PreviewBlockKind::Heading => ChatBlockKind::Heading,
                PreviewBlockKind::Code => ChatBlockKind::Code,
                PreviewBlockKind::Quote => ChatBlockKind::Quote,
                PreviewBlockKind::Rule => ChatBlockKind::Rule,
                PreviewBlockKind::Table => ChatBlockKind::Table,
                PreviewBlockKind::Image => ChatBlockKind::Image,
            },
            level: block.level,
            blank_lines: block.blank_lines,
            table_rows: table_rows(&block.table_rows),
            attachment: block.attachment,
            label: block.label,
            image_slot: block.image_slot,
        }
    }

    fn attachment(attachment: PreviewAttachment) -> ChatAttachment {
        ChatAttachment {
            id: attachment.id,
            name: attachment.name,
            description: attachment.description,
            size: attachment.size,
            previewable: attachment.previewable,
            byte_len: attachment.byte_len,
            inline_action: attachment.inline_action,
            glyph: attachment.glyph,
        }
    }

    fn page(blocks: Vec<PreviewBlock>, attachments: Vec<PreviewAttachment>) -> ModelRc<ChatPage> {
        let row = ChatRow {
            id: "post".into(),
            author: "Mobile design".into(),
            body: ModelRc::new(VecModel::from(
                blocks.into_iter().map(block).collect::<Vec<_>>(),
            )),
            intent: ChatIntent::Note,
            reply: false,
            source: false,
            coordinator: false,
            backend: false,
            timestamp: Default::default(),
            attachments: ModelRc::new(VecModel::from(
                attachments.into_iter().map(attachment).collect::<Vec<_>>(),
            )),
        };
        ModelRc::new(VecModel::from(vec![ChatPage {
            rows: ModelRc::new(VecModel::from(vec![row])),
        }]))
    }

    fn blocks(body: &str) -> Vec<PreviewBlock> {
        let model = chat_markdown(body);
        (0..model.row_count())
            .filter_map(|index| model.row_data(index))
            .collect()
    }

    #[test]
    fn production_chat_routes_prose_autolink_table_and_inline_attachment_links() {
        let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        set_platform(Box::new(Surface(surface.clone()))).expect("set test platform");
        let fixture = ChatLinkFixture::new().expect("create fixture");
        surface.set_size(PhysicalSize::new(420, 560));
        fixture.show().expect("show fixture");
        let opened = Rc::new(RefCell::new(Vec::<String>::new()));
        let previews = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        let capture_opened = opened.clone();
        fixture.on_open_link(move |url| capture_opened.borrow_mut().push(url.to_string()));
        let capture_previews = previews.clone();
        fixture.on_preview_attachment(move |post, id| {
            capture_previews
                .borrow_mut()
                .push((post.to_string(), id.to_string()))
        });
        let backs = Rc::new(RefCell::new(0usize));
        let capture_backs = backs.clone();
        fixture.on_back(move || *capture_backs.borrow_mut() += 1);
        let mut pixels = vec![Rgb8Pixel::default(); 420 * 560];
        fn render(surface: &Rc<MinimalSoftwareWindow>, pixels: &mut [Rgb8Pixel]) {
            slint::platform::update_timers_and_animations();
            surface.draw_if_needed(|renderer| {
                let _ = renderer.render(pixels, 420);
            });
        }
        fn click(
            fixture: &ChatLinkFixture,
            surface: &Rc<MinimalSoftwareWindow>,
            pixels: &mut [Rgb8Pixel],
            x: f32,
            y: f32,
        ) {
            let position = LogicalPosition::new(x, y);
            for event in [
                WindowEvent::PointerPressed {
                    position,
                    button: PointerEventButton::Left,
                },
                WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                },
            ] {
                fixture.window().dispatch_event(event);
            }
            render(surface, pixels);
        }

        fixture.set_history(page(blocks("[site](https://example.test/prose)"), vec![]));
        render(&surface, &mut pixels);
        click(&fixture, &surface, &mut pixels, 20.0, 150.0);
        assert_eq!(opened.borrow().as_slice(), ["https://example.test/prose"]);
        assert!(previews.borrow().is_empty());

        // Leaving chat disables the shared route, so a lingering tap must not open links.
        opened.borrow_mut().clear();
        fixture.set_active(false);
        render(&surface, &mut pixels);
        click(&fixture, &surface, &mut pixels, 20.0, 150.0);
        assert!(opened.borrow().is_empty());
        fixture.set_active(true);
        render(&surface, &mut pixels);

        opened.borrow_mut().clear();
        fixture.set_history(page(blocks("<https://example.test/auto>"), vec![]));
        render(&surface, &mut pixels);
        click(&fixture, &surface, &mut pixels, 20.0, 150.0);
        assert_eq!(opened.borrow().as_slice(), ["https://example.test/auto"]);

        opened.borrow_mut().clear();
        fixture.set_history(page(
            blocks("| Site |\n| --- |\n| [table](https://example.test/table) |"),
            vec![],
        ));
        render(&surface, &mut pixels);
        click(&fixture, &surface, &mut pixels, 32.0, 190.0);
        assert_eq!(opened.borrow().as_slice(), ["https://example.test/table"]);

        opened.borrow_mut().clear();
        let body = "[File 1]";
        let caption = AttachmentCaption {
            range: 0..body.len(),
            action_key: "bkpr-inline:post:0",
            glyph: None,
        };
        let caption_blocks = chat_markdown_with_attachments(body, &[], [caption]);
        let caption_block: Vec<_> = (0..caption_blocks.row_count())
            .filter_map(|index| caption_blocks.row_data(index))
            .collect();
        let inline = PreviewAttachment {
            id: "file-1".into(),
            name: "File 1.png".into(),
            description: Default::default(),
            size: "1.0 KiB".into(),
            previewable: true,
            byte_len: 1024,
            inline_action: "bkpr-inline:post:0".into(),
            glyph: Default::default(),
        };
        fixture.set_history(page(caption_block, vec![inline]));
        render(&surface, &mut pixels);
        click(&fixture, &surface, &mut pixels, 32.0, 150.0);
        assert_eq!(
            previews.borrow().as_slice(),
            [("post".to_owned(), ":styled:bkpr-inline:post:0".to_owned())]
        );
        assert!(opened.borrow().is_empty());

        // A drag from plain prose onto a link must select, not open the destination.
        opened.borrow_mut().clear();
        fixture.set_history(page(
            blocks("p [long-link](https://example.test/drag)"),
            vec![],
        ));
        render(&surface, &mut pixels);
        let start = LogicalPosition::new(20.0, 150.0);
        let end = LogicalPosition::new(80.0, 150.0);
        for event in [
            WindowEvent::PointerPressed {
                position: start,
                button: PointerEventButton::Left,
            },
            WindowEvent::PointerMoved { position: end },
            WindowEvent::PointerReleased {
                position: end,
                button: PointerEventButton::Left,
            },
        ] {
            fixture.window().dispatch_event(event);
        }
        render(&surface, &mut pixels);
        assert!(
            opened.borrow().is_empty(),
            "drag opened {:?}",
            opened.borrow()
        );
        click(&fixture, &surface, &mut pixels, 80.0, 150.0);
        assert_eq!(opened.borrow().as_slice(), ["https://example.test/drag"]);

        // The channel menu dismissal layer must still receive taps on blank chrome.
        opened.borrow_mut().clear();
        fixture.set_channels_open(true);
        render(&surface, &mut pixels);
        click(&fixture, &surface, &mut pixels, 210.0, 520.0);
        assert_eq!(*backs.borrow(), 1);
        assert!(opened.borrow().is_empty());
    }
}
