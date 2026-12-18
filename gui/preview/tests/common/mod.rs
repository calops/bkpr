#![allow(dead_code)]

use slint::platform::{
    Platform, PointerEventButton, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use slint::{LogicalPosition, ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

static RUN_LOCK: Mutex<()> = Mutex::new(());
static PLATFORM: LazyLock<()> = LazyLock::new(|| {
    slint::platform::set_platform(Box::new(GuiPlatform)).unwrap();
});
static CLOCK_MS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static PENDING_SURFACE: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

struct GuiPlatform;

impl Platform for GuiPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let window: Rc<dyn WindowAdapter> = PENDING_SURFACE.with(|pending| {
            pending
                .borrow_mut()
                .take()
                .unwrap_or_else(|| MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        });
        Ok(window)
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(CLOCK_MS.load(Ordering::Relaxed))
    }
}

/// Serialized Slint runtime with a software surface, clock and pointer helpers.
pub struct Runtime {
    pub surface: Rc<MinimalSoftwareWindow>,
    pub clock: Rc<Cell<Duration>>,
    _lock: MutexGuard<'static, ()>,
}

impl Runtime {
    pub fn new() -> Self {
        let lock = RUN_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        LazyLock::force(&PLATFORM);
        let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        PENDING_SURFACE.with(|pending| {
            *pending.borrow_mut() = Some(surface.clone());
        });
        let clock = Rc::new(Cell::new(Duration::from_millis(
            CLOCK_MS.load(Ordering::Relaxed),
        )));
        Self {
            surface,
            clock,
            _lock: lock,
        }
    }

    pub fn advance(&self, ms: u64) {
        let next = self.clock.get() + Duration::from_millis(ms);
        self.clock.set(next);
        CLOCK_MS.store(next.as_millis() as u64, Ordering::Relaxed);
        slint::platform::update_timers_and_animations();
    }

    pub fn settle(&self) {
        for _ in 0..30 {
            self.advance(16);
        }
    }

    pub fn click(&self, window: &slint::Window, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        window.dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        window.dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        self.advance(16);
    }

    pub fn wheel(&self, window: &slint::Window, x: f32, y: f32, delta_y: f32) {
        window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(x, y),
            delta_x: 0.0,
            delta_y,
        });
        self.advance(16);
    }
}

pub fn rows<T: Clone + 'static>(values: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(values))
}
