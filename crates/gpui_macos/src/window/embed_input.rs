use super::*;
use gpui::{MouseExitEvent, ScrollDelta, ScrollWheelEvent, TouchPhase};
use serde_json::Value;

const NS_EVENT_PHASE_BEGAN: u64 = 1;
const NS_EVENT_PHASE_ENDED: u64 = 8;
const NS_EVENT_PHASE_MAY_BEGIN: u64 = 32;
const NS_KEY_DOWN: u64 = 10;
const NS_KEY_UP: u64 = 11;

pub(super) fn start(window_state: &Arc<Mutex<MacWindowState>>) {
    let weak = Arc::downgrade(window_state);
    let lock = window_state.lock();
    let Some(embed) = lock.embed.as_ref() else {
        return;
    };
    embed.start_reader(move |message| {
        let weak = weak.clone();
        DispatchQueue::main().exec_async(move || {
            if let Some(window_state) = weak.upgrade() {
                handle(&window_state, &message);
            }
        });
    });
}

fn handle(window_state: &Arc<Mutex<MacWindowState>>, message: &Value) {
    let (native_window, native_view, height) = {
        let lock = window_state.lock();
        (
            lock.native_window,
            lock.native_view.as_ptr(),
            lock.content_size().height,
        )
    };
    match message["type"].as_str() {
        Some("mouse") if message["kind"] == "exited" => dispatch(
            window_state,
            PlatformInput::MouseExited(MouseExitEvent {
                position: point(
                    px(number(message, "x") as f32),
                    px(number(message, "y") as f32),
                ),
                pressed_button: None,
                modifiers: modifiers(message["modifiers"].as_u64().unwrap_or(0)),
            }),
        ),
        Some("mouse") if message["button"].as_u64().unwrap_or(0) != 0 => {
            secondary_mouse(window_state, message)
        }
        Some("mouse") => mouse(native_window, native_view, height, message),
        Some("scroll") => scroll(window_state, message),
        Some("key") => key(native_window, native_view, message),
        Some("flags") => flags(window_state, message),
        Some("insertText") => insert(native_view, message),
        Some("setMarkedText") => {
            mark(native_view, message);
            reply_rect(window_state, native_view, 0, &Value::Null);
        }
        Some("firstRect") => reply_rect(
            window_state,
            native_view,
            message["id"].as_u64().unwrap_or(0),
            &message["range"],
        ),
        Some("unmarkText") => unmark_text(unsafe { &*native_view }, sel!(unmarkText)),
        Some("focus") => focus(window_state, message["active"].as_bool().unwrap_or(false)),
        Some("resize") => resize(native_window, message),
        Some("drop") => file_drop(window_state, message),
        Some("redraw") => redraw(window_state),
        _ => log::warn!("embed: unknown host message: {message}"),
    }
}

fn mouse(native_window: id, native_view: id, height: Pixels, message: &Value) {
    let button = message["button"].as_u64().unwrap_or(0);
    let event_type: u64 = match (message["kind"].as_str(), button) {
        (Some("down"), 0) => 1,
        (Some("up"), 0) => 2,
        (Some("down"), 1) => 3,
        (Some("up"), 1) => 4,
        (Some("moved"), _) => 5,
        (Some("dragged"), 0) => 6,
        (Some("dragged"), 1) => 7,
        (Some("down"), _) => 25,
        (Some("up"), _) => 26,
        (Some("dragged"), _) => 27,
        _ => return,
    };
    let location = NSPoint::new(
        number(message, "x"),
        height.as_f32() as f64 - number(message, "y"),
    );
    let selector = match event_type {
        1 => sel!(mouseDown:),
        2 => sel!(mouseUp:),
        3 => sel!(rightMouseDown:),
        4 => sel!(rightMouseUp:),
        5 => sel!(mouseMoved:),
        6 => sel!(mouseDragged:),
        7 => sel!(rightMouseDragged:),
        25 => sel!(otherMouseDown:),
        26 => sel!(otherMouseUp:),
        _ => sel!(otherMouseDragged:),
    };
    unsafe {
        let event: id = msg_send![
            class!(NSEvent),
            mouseEventWithType: event_type
            location: location
            modifierFlags: message["modifiers"].as_u64().unwrap_or(0)
            timestamp: uptime()
            windowNumber: window_number(native_window)
            context: nil
            eventNumber: 0 as NSInteger
            clickCount: message["clickCount"].as_i64().unwrap_or(1) as NSInteger
            pressure: number(message, "pressure") as f32
        ];
        if !event.is_null() {
            handle_view_event(&*native_view, selector, event);
        }
    }
}

fn secondary_mouse(window_state: &Arc<Mutex<MacWindowState>>, message: &Value) {
    let button = match message["button"].as_u64() {
        Some(1) => MouseButton::Right,
        _ => MouseButton::Middle,
    };
    let position = point(
        px(number(message, "x") as f32),
        px(number(message, "y") as f32),
    );
    let modifiers = modifiers(message["modifiers"].as_u64().unwrap_or(0));
    let click_count = message["clickCount"].as_u64().unwrap_or(1) as usize;
    let event = match message["kind"].as_str() {
        Some("down") => PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers,
            click_count,
            first_mouse: false,
        }),
        Some("up") => PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers,
            click_count,
        }),
        Some("dragged") => PlatformInput::MouseMove(MouseMoveEvent {
            position,
            pressed_button: Some(button),
            modifiers,
        }),
        _ => return,
    };
    dispatch(window_state, event);
}

fn scroll(window_state: &Arc<Mutex<MacWindowState>>, message: &Value) {
    let phase = message["phase"].as_u64().unwrap_or(0);
    let touch_phase = if phase & (NS_EVENT_PHASE_BEGAN | NS_EVENT_PHASE_MAY_BEGIN) != 0 {
        TouchPhase::Started
    } else if phase & NS_EVENT_PHASE_ENDED != 0 {
        TouchPhase::Ended
    } else {
        TouchPhase::Moved
    };
    let raw = point(number(message, "dx") as f32, number(message, "dy") as f32);
    let delta = if message["precise"].as_bool().unwrap_or(false) {
        ScrollDelta::Pixels(raw.map(px))
    } else {
        ScrollDelta::Lines(raw)
    };
    dispatch(
        window_state,
        PlatformInput::ScrollWheel(ScrollWheelEvent {
            position: point(
                px(number(message, "x") as f32),
                px(number(message, "y") as f32),
            ),
            delta,
            touch_phase,
            modifiers: modifiers(message["modifiers"].as_u64().unwrap_or(0)),
        }),
    );
}

fn key(native_window: id, native_view: id, message: &Value) {
    let down = message["kind"].as_str() == Some("down");
    let flags = message["modifiers"].as_u64().unwrap_or(0);
    unsafe {
        let event: id = msg_send![
            class!(NSEvent),
            keyEventWithType: if down { NS_KEY_DOWN } else { NS_KEY_UP }
            location: NSPoint::new(0., 0.)
            modifierFlags: flags
            timestamp: uptime()
            windowNumber: window_number(native_window)
            context: nil
            characters: ns_string(message["characters"].as_str().unwrap_or(""))
            charactersIgnoringModifiers: ns_string(message["charactersIgnoringModifiers"].as_str().unwrap_or(""))
            isARepeat: message["repeat"].as_bool().unwrap_or(false) as BOOL
            keyCode: message["keyCode"].as_u64().unwrap_or(0) as u16
        ];
        if event.is_null() {
            return;
        }
        let command = NSEventModifierFlags::from_bits_truncate(flags)
            .contains(NSEventModifierFlags::NSCommandKeyMask);
        let view = &*native_view;
        if down && command && handle_key_event(view, event, true) == YES {
            return;
        }
        handle_key_event(view, event, false);
    }
}

fn flags(window_state: &Arc<Mutex<MacWindowState>>, message: &Value) {
    let flags = message["modifiers"].as_u64().unwrap_or(0);
    let changed = ModifiersChangedEvent {
        modifiers: modifiers(flags),
        capslock: Capslock {
            on: NSEventModifierFlags::from_bits_truncate(flags)
                .contains(NSEventModifierFlags::NSAlphaShiftKeyMask),
        },
    };
    {
        let mut lock = window_state.lock();
        if let Some(PlatformInput::ModifiersChanged(previous)) =
            &lock.previous_modifiers_changed_event
            && previous.modifiers == changed.modifiers
            && previous.capslock == changed.capslock
        {
            return;
        }
        lock.previous_modifiers_changed_event =
            Some(PlatformInput::ModifiersChanged(changed.clone()));
    }
    let event = PlatformInput::ModifiersChanged(changed);
    dispatch(window_state, event);
}

fn insert(native_view: id, message: &Value) {
    let text = unsafe { ns_string(message["text"].as_str().unwrap_or("")) };
    insert_text(
        unsafe { &*native_view },
        sel!(insertText:replacementRange:),
        text,
        range(&message["replacementRange"]),
    );
}

fn mark(native_view: id, message: &Value) {
    let text = unsafe { ns_string(message["text"].as_str().unwrap_or("")) };
    set_marked_text(
        unsafe { &*native_view },
        sel!(setMarkedText:selectedRange:replacementRange:),
        text,
        range(&message["selectedRange"]),
        range(&message["replacementRange"]),
    );
}

fn reply_rect(
    window_state: &Arc<Mutex<MacWindowState>>,
    native_view: id,
    request: u64,
    range: &Value,
) {
    let (offset, length) = match range.as_array().map(|items| items.as_slice()) {
        Some([location, length]) => (
            location.as_u64().unwrap_or(0) as usize,
            length.as_u64().unwrap_or(0) as usize,
        ),
        _ => (0, 0),
    };
    let rect = with_input_handler(unsafe { &*native_view }, |input_handler| {
        let base = input_handler
            .marked_text_range()
            .map(|range| range.start)
            .or_else(|| {
                input_handler
                    .selected_text_range(false)
                    .map(|selection| selection.range.start)
            })?;
        let start = base + offset;
        input_handler.bounds_for_range(start..start + length)
    })
    .flatten()
    .map(|bounds| {
        [
            bounds.origin.x.as_f32() as f64,
            bounds.origin.y.as_f32() as f64,
            bounds.size.width.as_f32() as f64,
            bounds.size.height.as_f32() as f64,
        ]
    });
    if let Some(embed) = window_state.lock().embed.as_ref() {
        embed.send_rect(request, rect);
    }
}

fn focus(window_state: &Arc<Mutex<MacWindowState>>, active: bool) {
    let lock = window_state.lock();
    let Some(embed) = lock.embed.as_ref() else {
        return;
    };
    if embed.is_active() == active {
        return;
    }
    embed.set_active(active);
    lock.cursor_visible.store(true, Ordering::Relaxed);
    let executor = lock.foreground_executor.clone();
    drop(lock);
    let window_state = window_state.clone();
    executor
        .spawn(async move {
            let mut lock = window_state.lock();
            if let Some(mut callback) = lock.activate_callback.take() {
                drop(lock);
                callback(active);
                lock = window_state.lock();
                lock.activate_callback = Some(callback);
            }
        })
        .detach();
}

fn file_drop(window_state: &Arc<Mutex<MacWindowState>>, message: &Value) {
    let position = point(
        px(number(message, "x") as f32),
        px(number(message, "y") as f32),
    );
    let event = match message["phase"].as_str() {
        Some("entered") => {
            let paths = message["paths"]
                .as_array()
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(|path| path.as_str().map(PathBuf::from))
                        .collect::<SmallVec<_>>()
                })
                .unwrap_or_default();
            FileDropEvent::Entered {
                position,
                paths: ExternalPaths(paths),
            }
        }
        Some("pending") => FileDropEvent::Pending { position },
        Some("submit") => FileDropEvent::Submit { position },
        Some("exited") => FileDropEvent::Exited,
        Some("ended") => FileDropEvent::Ended,
        _ => return,
    };
    send_file_drop_event(window_state.clone(), event);
}

fn redraw(window_state: &Arc<Mutex<MacWindowState>>) {
    let Some(mut callback) = window_state.lock().request_frame_callback.take() else {
        return;
    };
    callback(RequestFrameOptions {
        require_presentation: true,
        force_render: true,
        ..Default::default()
    });
    window_state.lock().request_frame_callback = Some(callback);
}

fn resize(native_window: id, message: &Value) {
    let (width, height) = (number(message, "width"), number(message, "height"));
    if width < 1. || height < 1. {
        return;
    }
    unsafe {
        let content = NSRect::new(
            NSPoint::new(number(message, "screenX"), number(message, "screenY")),
            NSSize::new(width, height),
        );
        let frame: NSRect = msg_send![native_window, frameRectForContentRect: content];
        let () = msg_send![native_window, setFrame: frame display: NO];
    }
}

fn dispatch(window_state: &Arc<Mutex<MacWindowState>>, event: PlatformInput) {
    let mut lock = window_state.lock();
    lock.cursor_visible.store(true, Ordering::Relaxed);
    if let Some(mut callback) = lock.event_callback.take() {
        drop(lock);
        callback(event);
        window_state.lock().event_callback = Some(callback);
    }
}

fn modifiers(flags: u64) -> Modifiers {
    let flags = NSEventModifierFlags::from_bits_truncate(flags);
    Modifiers {
        control: flags.contains(NSEventModifierFlags::NSControlKeyMask),
        alt: flags.contains(NSEventModifierFlags::NSAlternateKeyMask),
        shift: flags.contains(NSEventModifierFlags::NSShiftKeyMask),
        platform: flags.contains(NSEventModifierFlags::NSCommandKeyMask),
        function: flags.contains(NSEventModifierFlags::NSFunctionKeyMask),
    }
}

fn range(value: &Value) -> NSRange {
    match value.as_array().map(|items| items.as_slice()) {
        Some([location, length]) => NSRange {
            location: location.as_u64().unwrap_or(0) as NSUInteger,
            length: length.as_u64().unwrap_or(0) as NSUInteger,
        },
        _ => NSRange {
            location: NSNotFound as NSUInteger,
            length: 0,
        },
    }
}

fn number(message: &Value, key: &str) -> f64 {
    message[key].as_f64().unwrap_or(0.)
}

fn uptime() -> f64 {
    unsafe {
        let info: id = msg_send![class!(NSProcessInfo), processInfo];
        msg_send![info, systemUptime]
    }
}

fn window_number(native_window: id) -> NSInteger {
    unsafe { msg_send![native_window, windowNumber] }
}
