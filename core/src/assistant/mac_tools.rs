//! The Mac's tools (docs/assistant.md, The Mac): what plays, what the user
//! is looking at, the screen's text. Read only when the model calls them,
//! that is when the user asks ("what song is this?", "what's on my
//! screen?"). Found like a service's tools (service "Mac"), and given to
//! Gemini Live as they are: they are few, and asked for by voice.
//!
//! `mac_look` and `mac_point` guide the user through a task on screen, a
//! step at a time, as many steps as it takes: look, say what to do and draw
//! a box round the place; `mac_point` waits for the user's click in it and
//! looks again, so the model goes on to the next step in the same turn.

use serde_json::{Value, json};

use super::ExternalTool;
use crate::mac;

/// The service the tools are found under, and the board's errand shows.
pub const SERVICE: &str = "Mac";

/// The tools; none on a computer that isn't a Mac.
pub fn tools() -> Vec<ExternalTool> {
    if !mac::available() {
        return Vec::new();
    }
    let tool = |name: &str, description: &str, input_schema: Value| ExternalTool {
        name: name.into(),
        service: SERVICE.into(),
        description: description.into(),
        input_schema,
        acts: false,
    };
    vec![
        tool(
            "mac_now_playing",
            "The song, podcast or video playing on the user's Mac now, from any app (Spotify, Music, YouTube in a browser...): title, artist, album, app, playing or paused, position and length. For \"what song is this?\", \"who sings it?\".",
            json!({"type": "object", "properties": {}}),
        ),
        tool(
            "mac_context",
            "What the user is doing on the Mac now: the app in front, its window's title, the web page open in the browser (address and title), the text they selected, and what plays. For \"what am I looking at?\", \"this page\", \"the text I selected\".",
            json!({"type": "object", "properties": {}}),
        ),
        tool(
            "mac_screen",
            "The text on the user's screen now, read on the Mac itself: the front window's, or the whole screen's with `whole`. For \"read this\", \"what does this error say?\", \"summarize what's on my screen\". It reads text only, not pictures.",
            json!({"type": "object", "properties": {"whole": {"type": "boolean", "description": "The whole screen rather than the front window (default false)"}}}),
        ),
        tool(
            "mac_look",
            "Look at the window the user works in to guide them on screen: its buttons, menus, fields and text, each with an id and where it is. Use it when the user asks how to do something on the Mac, where to click, or for help with a problem or error they see; then point at the place with mac_point. Look once per step: looking again shows the same window. If what they want isn't in the list (an icon with no name, something covering it), say so and tell them what you do see. `whole` for the whole screen.",
            json!({"type": "object", "properties": {"whole": {"type": "boolean", "description": "The whole screen rather than the window (default false)"}}}),
        ),
        tool(
            "mac_point",
            "Draw a big pulsing box round a place on the user's screen, with a short label beside it, to show where to click or type: one step at a time. Give the `id` from mac_look's last list (or a `frame` taken from a line of it, never a guess) and the `label` in the user's language (\"Click here\", \"Type your email here\"). Say the step in one short sentence before calling it. It waits until the user clicks in the box (or its time runs out) and then returns what the window shows now, with new ids: point at the next step the same way, until the task is done. `clear` takes the box away. It only shows: the user clicks and types.",
            json!({"type": "object", "properties": {
                "id": {"type": "integer", "description": "The thing to point at, from mac_look's last list"},
                "frame": {"type": "array", "items": {"type": "number"}, "description": "Instead of id: x, y, width, height in mac_look's screen points"},
                "label": {"type": "string", "description": "A few words beside the box, in the user's language"},
                "seconds": {"type": "integer", "description": "How long it stays at most (default 60)"},
                "clear": {"type": "boolean", "description": "Take the box away instead"}
            }}),
        ),
    ]
}

/// Run one of the Mac's tools; None for any other name.
pub(super) fn call(name: &str, input: &Value) -> Option<Result<String, String>> {
    if !name.starts_with("mac_") || !mac::available() {
        return None;
    }
    Some(match name {
        "mac_now_playing" => mac::now_playing().map(|v| mac::describe_playing(&v)),
        "mac_context" => mac::context().map(|v| mac::describe_context(&v).to_string()),
        "mac_screen" => mac::screen(input["whole"].as_bool().unwrap_or(false)).map(|v| screen_text(&v)),
        "mac_look" => look(input["whole"].as_bool().unwrap_or(false)),
        "mac_point" => point(input),
        _ => return None,
    })
}

/// Looks in a row with no box between them: more than this is a model
/// looking again for what isn't there (a turn once looked 16 times).
const LOOKS_IN_A_ROW: u32 = 2;

fn look(whole: bool) -> Result<String, String> {
    let n = mac::look_counted();
    if n > LOOKS_IN_A_ROW {
        return Ok(format!(
            "Not looked: that would be look {n} in a row and the window is the same. Don't call mac_look again now. If the place is in the last list, mac_point it; if not, tell the user in one or two short sentences what you see instead (something covering it, another page open) and what they could do."
        ));
    }
    mac::elements(whole).map(|v| mac::describe_elements(&v))
}

fn point(input: &Value) -> Result<String, String> {
    if input["clear"] == true {
        mac::clear_point();
        return Ok("the box is gone".into());
    }
    let label = input["label"].as_str().unwrap_or_default();
    let seconds = input["seconds"].as_u64().unwrap_or(60).clamp(3, 600) as u32;
    let (frame, what) = match (input["id"].as_u64(), input["frame"].as_array()) {
        (Some(id), _) => mac::seen(id).ok_or(format!("no {id} in the last look: call mac_look first"))?,
        (None, Some(n)) if n.len() == 4 => {
            let n: Vec<f64> = n.iter().filter_map(Value::as_f64).collect();
            if n.len() != 4 || n[2] <= 0.0 || n[3] <= 0.0 {
                return Err("frame: x, y, width, height".into());
            }
            ([n[0], n[1], n[2], n[3]], String::new())
        }
        _ => return Err("give the id from mac_look, or a frame".into()),
    };
    let generation = mac::point(frame, label, seconds)?;
    let round = if what.is_empty() { String::new() } else { format!(" round \"{what}\"") };
    Ok(match mac::wait_point(generation) {
        mac::Gone::Clicked => {
            // Let the click open its menu or page before looking.
            std::thread::sleep(SETTLE);
            match mac::elements(false) {
                Ok(v) => format!(
                    "The user clicked in the box{round}: that step is done. What they see now:\n{}\nIf the task needs another step, say it in one short sentence and mac_point the next place. If it is done, say so in a few words.",
                    mac::describe_elements(&v)
                ),
                Err(e) => format!("The user clicked in the box{round}: that step is done. Looking again failed ({e}); call mac_look for the next step."),
            }
        }
        mac::Gone::Time => format!("The user didn't click in the box{round} in {seconds} s and it is gone. Ask in a short sentence whether they found it; don't point again unless they want."),
        mac::Gone::Stopped => "The box was taken away: the user asked something else. Stop guiding.".into(),
    })
}

/// After a click, the time an app takes to open what was clicked.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(700);

fn screen_text(v: &Value) -> String {
    let what = match v["window"].as_str().filter(|w| !w.is_empty()) {
        Some(window) => format!("{}, window \"{window}\"", v["app"].as_str().unwrap_or_default()),
        None => "the whole screen".into(),
    };
    let text = v["text"].as_str().unwrap_or_default();
    if text.trim().is_empty() {
        return format!("{what}: no text on it");
    }
    let cut = if v["cut"] == true { "\n(cut here: there is more)" } else { "" };
    format!("{what}, its text top to bottom:\n{text}{cut}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_says_where_the_text_is_from() {
        let v = json!({"app": "Xcode", "window": "main.swift", "text": "let a = 1"});
        assert_eq!(screen_text(&v), "Xcode, window \"main.swift\", its text top to bottom:\nlet a = 1");
        assert_eq!(screen_text(&json!({"app": "Finder", "whole_screen": true, "text": " "})), "the whole screen: no text on it");
    }

    #[test]
    fn pointing_needs_a_place() {
        if mac::available() {
            assert!(call("mac_point", &json!({"id": 999_999})).unwrap().unwrap_err().contains("mac_look first"));
            assert!(call("mac_point", &json!({"label": "here"})).unwrap().is_err());
            assert!(call("mac_point", &json!({"frame": [1, 2, 0, 3]})).unwrap().is_err());
        }
    }

    #[test]
    fn other_names_are_not_the_macs() {
        assert!(call("meeting_list", &json!({})).is_none());
    }
}
