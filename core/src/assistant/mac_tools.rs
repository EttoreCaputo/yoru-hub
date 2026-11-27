//! The Mac's tools (docs/assistant.md, The Mac): what plays, what the user
//! is looking at, the screen's text. Read only when the model calls them,
//! that is when the user asks ("what song is this?", "what's on my
//! screen?"). Found like a service's tools (service "Mac"), and given to
//! Gemini Live as they are: they are few, and asked for by voice.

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
            "The text on the user's screen now, read on the Mac itself: the front window's, or the whole screen's with `whole`. For \"read this\", \"what does this error say?\", \"summarize what's on my screen\". It reads text only, not pictures; nothing is kept.",
            json!({"type": "object", "properties": {"whole": {"type": "boolean", "description": "The whole screen rather than the front window (default false)"}}}),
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
        _ => return None,
    })
}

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
    fn other_names_are_not_the_macs() {
        assert!(call("meeting_list", &json!({})).is_none());
    }
}
