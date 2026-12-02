//! Chords against held mouse clicks: whatever ends a press, every synthetic
//! button that went down comes back up, and only when its owner ends.
//!
//! The rig runs the real worker transitions into the real event handler and
//! records the mouse edges instead of posting them. Recording also arms held
//! output, which Linux itself does not have yet.

use std::sync::atomic::Ordering;

use openlogi_core::binding::MouseButton;
use openlogi_inject::{MouseEdge, record_mouse_edges};

use super::*;
use crate::runtime::button::ShutdownRequest;
use crate::runtime::{ActionExecutor, ButtonEventHandler};

const DOWN_BACK: MouseEdge = MouseEdge::Down(MouseButton::Back);
const UP_BACK: MouseEdge = MouseEdge::Up(MouseButton::Back);
const DOWN_FORWARD: MouseEdge = MouseEdge::Down(MouseButton::Forward);
const UP_FORWARD: MouseEdge = MouseEdge::Up(MouseButton::Forward);
const DOWN_MIDDLE: MouseEdge = MouseEdge::Down(MouseButton::Middle);
const UP_MIDDLE: MouseEdge = MouseEdge::Up(MouseButton::Middle);
const DOWN_RIGHT: MouseEdge = MouseEdge::Down(MouseButton::Right);
const UP_RIGHT: MouseEdge = MouseEdge::Up(MouseButton::Right);

fn executor() -> ActionExecutor {
    ActionExecutor {
        dpi_cycle: Arc::default(),
        pointer_speeds: Arc::default(),
        access: crate::hardware::DeviceAccess {
            channel: openlogi_hid::CaptureChannelSlot::default(),
            registry: openlogi_hid::ChannelRegistry::default(),
            receiver_access: crate::receiver_access::ReceiverAccess::default(),
            device_io: openlogi_hid::device_io_channel().1,
            transport_turns: crate::hardware::TransportTurns::default(),
        },
        requests: tokio::sync::mpsc::unbounded_channel().0,
    }
}

/// Back and Forward, each bound to its own native click, with Back+Forward
/// bound to a chord click.
struct Rig {
    start: Instant,
    chords: ChordTable,
    state: ButtonState,
    handler: ButtonEventHandler,
    /// Owns the recorder, so it outlives the handler declared above it.
    recorded: Box<dyn Fn() -> Vec<MouseEdge>>,
    _commands: mpsc::SyncSender<ButtonCommand>,
    queue: mpsc::Receiver<ButtonCommand>,
    shutdown_requests: mpsc::Sender<ShutdownRequest>,
    shutdown: mpsc::Receiver<ShutdownRequest>,
    shared_generation: AtomicU64,
    generation: u64,
    numbers: u64,
}

impl Rig {
    fn new(chord_click: Action) -> Self {
        let recorder = record_mouse_edges();
        let (commands, queue) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        let (shutdown_requests, shutdown) = mpsc::channel();
        Self {
            start: Instant::now(),
            // Long enough that the wall clock a command is processed under
            // never expires a window. Timers are driven with explicit times.
            chords: ChordTable::new(
                "mouse",
                Duration::from_mins(1),
                [(id(ButtonId::Back, ButtonId::Forward), chord_click)],
            ),
            state: ButtonState::default(),
            handler: ButtonEventHandler::new(executor()),
            recorded: Box::new(move || recorder.edges()),
            _commands: commands,
            queue,
            shutdown_requests,
            shutdown,
            shared_generation: AtomicU64::new(0),
            generation: 0,
            numbers: 0,
        }
    }

    fn input(&mut self, input: ButtonInput) {
        let handler = &mut self.handler;
        process_input(&mut self.state, input, &mut |event| handler.handle(event));
    }

    fn down_from(&mut self, source: ButtonSource, button: ButtonId, solo: Action) -> PressToken {
        self.numbers += 1;
        let binding = Binding::Single(solo);
        let press = press_from(
            source,
            self.numbers,
            button,
            Some(&binding),
            &self.chords,
            self.start,
        );
        let token = press.token.clone();
        self.input(ButtonInput::Down(press));
        token
    }

    fn down(&mut self, button: ButtonId, solo: Action) -> PressToken {
        self.down_from(ButtonSource::current_hook(), button, solo)
    }

    fn down_back(&mut self) -> PressToken {
        self.down(ButtonId::Back, Action::MouseBack)
    }

    fn down_forward(&mut self) -> PressToken {
        self.down(ButtonId::Forward, Action::MouseForward)
    }

    fn up(&mut self, token: &PressToken) {
        self.input(up(&token.key, at(self.start, 500)));
    }

    /// Let every open window run out.
    fn expire_windows(&mut self) {
        let now = self.start + Duration::from_mins(2);
        let due = self.state.due_presses(now);
        let handler = &mut self.handler;
        emit_selected_due_presses(&mut self.state, &due, now, &mut |event| {
            handler.handle(event);
        });
    }

    /// One turn of the worker, taking up `first` if there is one. Returns
    /// whether the worker stops.
    fn turn(&mut self, first: Option<ButtonCommand>) -> bool {
        let handler = &mut self.handler;
        settle_due_presses(
            &self.queue,
            &self.shutdown,
            &self.shared_generation,
            &mut self.generation,
            &mut self.state,
            first,
            &mut |event| handler.handle(event),
        )
    }

    fn end(&mut self, ending: Ending) {
        match ending {
            Ending::CaptureReset => {
                let thread = std::thread::current().id();
                self.turn(Some(ButtonCommand::CancelHookThread(thread)));
            }
            Ending::HookStopped => {
                self.turn(Some(ButtonCommand::CancelHooks));
            }
            Ending::FocusChange => {
                self.shared_generation.fetch_add(1, Ordering::AcqRel);
                self.turn(Some(ButtonCommand::Wake));
            }
            Ending::PointerChange => {
                for press in self.state.active.values_mut() {
                    press.target = ActionDispatchTarget::Pointer {
                        target: openlogi_hook::PointerTarget::Desktop,
                        focus: crate::runtime::FocusBinding::Distinct,
                        fallback_safari_pid: None,
                    };
                }
                self.turn(Some(ButtonCommand::CancelPointerExcept(
                    openlogi_hook::PointerTarget::Unavailable,
                )));
            }
            Ending::AttributionLost => {
                let members: Vec<PressToken> = self
                    .state
                    .active
                    .values()
                    .filter(|press| press.button().is_some())
                    .map(|press| press.token.clone())
                    .collect();
                for member in members {
                    self.turn(Some(ButtonCommand::CancelStalePress(member)));
                }
            }
            Ending::Shutdown => {
                let (done, wait) = mpsc::sync_channel(1);
                self.shutdown_requests
                    .send(ShutdownRequest { done })
                    .expect("the rig holds the receiver");
                assert!(self.turn(None), "the worker stops");
                wait.try_recv().expect("shutdown is acknowledged");
            }
        }
    }

    fn edges(&self) -> Vec<MouseEdge> {
        (self.recorded)()
    }
}

/// Every way a press ends other than its own release.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// The hook thread dropped input, or its device went away.
    CaptureReset,
    /// The whole hook stopped.
    HookStopped,
    /// Focus moved to another app, or the configuration changed.
    FocusChange,
    /// The pointer moved to another window, with bindings following it.
    PointerChange,
    /// A press lost the device it was attributed to.
    AttributionLost,
    Shutdown,
}

const ENDINGS: [Ending; 6] = [
    Ending::CaptureReset,
    Ending::HookStopped,
    Ending::FocusChange,
    Ending::PointerChange,
    Ending::AttributionLost,
    Ending::Shutdown,
];

#[test]
fn a_solo_tap_inside_the_window_clicks_on_release() {
    let mut rig = Rig::new(Action::MiddleClick);
    let back = rig.down_back();
    assert_eq!(rig.edges(), [], "held back while a chord is possible");
    rig.up(&back);
    assert_eq!(rig.edges(), [DOWN_BACK, UP_BACK]);
}

#[test]
fn a_solo_hold_goes_down_at_the_windows_end_and_up_with_the_button() {
    let mut rig = Rig::new(Action::MiddleClick);
    let back = rig.down_back();
    rig.expire_windows();
    assert_eq!(rig.edges(), [DOWN_BACK]);
    rig.expire_windows();
    assert_eq!(rig.edges(), [DOWN_BACK], "no repeat while it is held");
    rig.up(&back);
    assert_eq!(rig.edges(), [DOWN_BACK, UP_BACK]);
}

#[test]
fn a_solo_another_button_interrupts_is_held_until_its_own_release() {
    let mut rig = Rig::new(Action::RightClick);
    let back = rig.down_back();
    let other = rig.down(ButtonId::MiddleClick, Action::MiddleClick);
    assert_eq!(rig.edges(), [DOWN_BACK, DOWN_MIDDLE]);
    rig.up(&other);
    rig.up(&back);
    assert_eq!(rig.edges(), [DOWN_BACK, DOWN_MIDDLE, UP_MIDDLE, UP_BACK]);
}

#[test]
fn a_partner_after_the_window_is_a_second_held_solo() {
    let mut rig = Rig::new(Action::MiddleClick);
    let back = rig.down_back();
    rig.expire_windows();
    let forward = rig.down_forward();
    assert_eq!(
        rig.edges(),
        [DOWN_BACK],
        "the partner waits for its own window"
    );
    rig.expire_windows();
    rig.up(&back);
    rig.up(&forward);
    assert_eq!(rig.edges(), [DOWN_BACK, DOWN_FORWARD, UP_BACK, UP_FORWARD]);
}

#[test]
fn a_chord_click_is_held_until_the_first_release_in_either_order() {
    for back_first in [true, false] {
        let mut rig = Rig::new(Action::MiddleClick);
        let back = rig.down_back();
        let forward = rig.down_forward();
        assert_eq!(rig.edges(), [DOWN_MIDDLE], "neither solo ran");
        rig.expire_windows();
        assert_eq!(rig.edges(), [DOWN_MIDDLE], "nor does one run later");
        let (first, second) = if back_first {
            (back, forward)
        } else {
            (forward, back)
        };
        rig.up(&first);
        assert_eq!(rig.edges(), [DOWN_MIDDLE, UP_MIDDLE]);
        rig.up(&second);
        assert_eq!(
            rig.edges(),
            [DOWN_MIDDLE, UP_MIDDLE],
            "the second release owes nothing, back first = {back_first}"
        );
    }
}

/// The chord presses the button a member's own solo would have pressed.
#[test]
fn a_chord_click_of_a_members_own_button_is_one_press() {
    let mut rig = Rig::new(Action::MouseBack);
    let back = rig.down_back();
    let forward = rig.down_forward();
    rig.up(&back);
    rig.up(&forward);
    assert_eq!(rig.edges(), [DOWN_BACK, UP_BACK]);
}

#[test]
fn a_member_tapped_again_under_the_other_one_is_a_balanced_solo() {
    let mut rig = Rig::new(Action::MiddleClick);
    rig.down_back();
    let forward = rig.down_forward();
    rig.up(&forward);
    let again = rig.down_forward();
    rig.up(&again);
    assert_eq!(
        rig.edges(),
        [DOWN_MIDDLE, UP_MIDDLE, DOWN_FORWARD, UP_FORWARD]
    );
}

/// A button already held for the same click, in either order of release.
#[test]
fn a_chord_and_another_button_holding_one_click_release_it_once() {
    for chord_ends_first in [true, false] {
        let mut rig = Rig::new(Action::MiddleClick);
        let other = rig.down(ButtonId::MiddleClick, Action::MiddleClick);
        let back = rig.down_back();
        rig.down_forward();
        assert_eq!(rig.edges(), [DOWN_MIDDLE], "one shared press");
        let (first, second) = if chord_ends_first {
            (back, other)
        } else {
            (other, back)
        };
        rig.up(&first);
        assert_eq!(rig.edges(), [DOWN_MIDDLE], "one owner is left");
        rig.up(&second);
        assert_eq!(rig.edges(), [DOWN_MIDDLE, UP_MIDDLE]);
    }
}

#[test]
fn a_canceled_press_inside_its_window_never_clicks() {
    for ending in ENDINGS {
        let mut rig = Rig::new(Action::MiddleClick);
        let back = rig.down_back();
        rig.end(ending);
        rig.expire_windows();
        rig.up(&back);
        assert_eq!(rig.edges(), [], "{ending:?}");
    }
}

#[test]
fn a_canceled_solo_hold_lets_its_button_up_once() {
    for ending in ENDINGS {
        let mut rig = Rig::new(Action::MiddleClick);
        let back = rig.down_back();
        rig.expire_windows();
        assert_eq!(rig.edges(), [DOWN_BACK], "{ending:?}");
        rig.end(ending);
        assert_eq!(rig.edges(), [DOWN_BACK, UP_BACK], "{ending:?}");
        rig.up(&back);
        assert_eq!(
            rig.edges(),
            [DOWN_BACK, UP_BACK],
            "{ending:?}: late release"
        );
    }
}

#[test]
fn a_canceled_chord_lets_its_button_up_once() {
    for ending in ENDINGS {
        let mut rig = Rig::new(Action::MiddleClick);
        let back = rig.down_back();
        let forward = rig.down_forward();
        assert_eq!(rig.edges(), [DOWN_MIDDLE], "{ending:?}");
        rig.end(ending);
        assert_eq!(rig.edges(), [DOWN_MIDDLE, UP_MIDDLE], "{ending:?}");
        rig.up(&forward);
        rig.up(&back);
        assert_eq!(
            rig.edges(),
            [DOWN_MIDDLE, UP_MIDDLE],
            "{ending:?}: late releases"
        );
    }
}

/// A button pressed again has lost its release, so whatever it held lets go.
#[test]
fn a_repeated_press_balances_a_held_solo_and_a_held_chord() {
    let mut rig = Rig::new(Action::MiddleClick);
    rig.down_back();
    rig.expire_windows();
    let again = rig.down_back();
    assert_eq!(rig.edges(), [DOWN_BACK, UP_BACK]);
    rig.up(&again);
    assert_eq!(rig.edges(), [DOWN_BACK, UP_BACK, DOWN_BACK, UP_BACK]);

    let mut rig = Rig::new(Action::MiddleClick);
    let back = rig.down_back();
    rig.down_forward();
    let again = rig.down_forward();
    assert_eq!(rig.edges(), [DOWN_MIDDLE, UP_MIDDLE]);
    rig.up(&again);
    rig.up(&back);
    assert_eq!(
        rig.edges(),
        [DOWN_MIDDLE, UP_MIDDLE, DOWN_FORWARD, UP_FORWARD]
    );
}

/// Each half of a chord can come from a different capture. Losing either one
/// alone ends the click, and the half that is left owes nothing.
#[test]
fn losing_one_of_a_chords_two_captures_lets_its_button_up() {
    for lose_hook in [true, false] {
        let mut rig = Rig::new(Action::MiddleClick);
        let session = ButtonSource::Hidpp(HidppSessionId::with_epoch("mouse", 7));
        let hook = rig.down_back();
        let hidpp = rig.down_from(session.clone(), ButtonId::Forward, Action::MouseForward);
        assert_eq!(rig.edges(), [DOWN_MIDDLE]);
        rig.turn(Some(if lose_hook {
            ButtonCommand::CancelHooks
        } else {
            ButtonCommand::CancelSource(session)
        }));
        assert_eq!(rig.edges(), [DOWN_MIDDLE, UP_MIDDLE]);
        rig.up(&hook);
        rig.up(&hidpp);
        assert_eq!(
            rig.edges(),
            [DOWN_MIDDLE, UP_MIDDLE],
            "lose hook = {lose_hook}"
        );
    }
}

/// Unwinding and process exit drop the handler without any terminal event.
#[test]
fn dropping_the_handler_lets_every_held_button_up() {
    let mut rig = Rig::new(Action::MiddleClick);
    rig.down(ButtonId::MiddleClick, Action::RightClick);
    rig.down_back();
    rig.down_forward();
    rig.handler = ButtonEventHandler::new(executor());
    let edges = rig.edges();
    let (downs, ups) = edges.split_at(2);
    assert_eq!(downs, [DOWN_RIGHT, DOWN_MIDDLE]);
    assert!(
        ups.len() == 2 && ups.contains(&UP_RIGHT) && ups.contains(&UP_MIDDLE),
        "{ups:?}"
    );
}
