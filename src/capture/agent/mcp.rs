//! Captures over the Model Context Protocol: JSON-RPC, one message per line.
//!
//! Only what a tool server needs is here: `initialize`, `ping`, `tools/list`
//! and `tools/call`. Tools take capture ids and never paths.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use super::cli::{clock, listing_line, span_ms};
use crate::capture::bundle::{
    Bundle, DEFAULT_FRAMES, Focus, Library, MAX_CELLS, MODEL_MAX_EDGE, Movie, ZoomOptions,
    agent_text, decode_png, encode_png, fitted, format_clock, zoom,
};
use crate::capture::model::Frame;

/// Newest first. A client asking for another version is offered the newest.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32_700;
const INVALID_REQUEST: i64 = -32_600;
const METHOD_NOT_FOUND: i64 = -32_601;
const INVALID_PARAMS: i64 = -32_602;

/// Claude refuses an image over 5 MB once encoded as base64.
const MAX_IMAGE_BYTES: usize = 3_600_000;
/// All of one reply's images, so a conversation keeps room for more.
const MAX_REPLY_BYTES: usize = 9_000_000;
const MAX_REPLY_FRAMES: usize = 8;

const INSTRUCTIONS: &str = "Screen captures the user recorded with Dictator: their screen, voice, \
clicks, keys and the ink they drew on it. When a message has a `[dictator-capture …]` header or \
the user mentions a capture or recording, call get_capture and look at its images before changing \
anything, then zoom_capture on whatever is unclear.";

/// Serves until `input` ends.
pub fn serve(
    library: &Library,
    movie: &dyn Movie,
    input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    for line in input.split(b'\n') {
        let line = line?;
        if line.trim_ascii().is_empty() {
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(message) => answer(library, movie, &message),
            Err(error) => Some(failure(Value::Null, PARSE_ERROR, &error.to_string())),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn failure(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The reply to one message; `None` for notifications and for replies, since
/// this server asks the client nothing.
fn answer(library: &Library, movie: &dyn Movie, message: &Value) -> Option<Value> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        if message.get("result").is_some() || message.get("error").is_some() {
            return None;
        }
        return Some(failure(Value::Null, INVALID_REQUEST, "not a request"));
    };
    let id = message.get("id")?.clone();
    let params = message.get("params").cloned().unwrap_or_default();
    let result = match method {
        "initialize" => initialize(&params),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            // Anything else would read as no arguments, and so as the latest
            // capture.
            let arguments = match params.get("arguments") {
                None | Some(Value::Null) => Arguments(Map::new()),
                Some(Value::Object(arguments)) => Arguments(arguments.clone()),
                Some(_) => {
                    let message = "arguments must be an object";
                    return Some(failure(id, INVALID_PARAMS, message));
                }
            };
            let called = match name {
                "list_captures" => list_captures(library, &arguments),
                "get_capture" => get_capture(library, &arguments),
                "zoom_capture" => zoom_capture(library, movie, &arguments),
                "get_capture_frames" => get_capture_frames(library, movie, &arguments),
                _ => {
                    let message = format!("there is no tool {name}");
                    return Some(failure(id, INVALID_PARAMS, &message));
                }
            };
            // The model should read why a call failed, so this is a result
            // and not a protocol error.
            match called {
                Ok(content) => json!({"content": content, "isError": false}),
                Err(error) => {
                    json!({"content": [text(format!("{error:#}"))], "isError": true})
                }
            }
        }
        _ => {
            let message = format!("there is no method {method}");
            return Some(failure(id, METHOD_NOT_FOUND, &message));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn initialize(params: &Value) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = asked
        .filter(|version| VERSIONS.contains(version))
        .unwrap_or(VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "dictator-capture", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

fn tools() -> Value {
    let id = json!({
        "type": "string",
        "description": "The capture's id, from the [dictator-capture …] text or list_captures. Defaults to `latest`.",
    });
    let full = json!({
        "type": "boolean",
        "description": "Show everything recorded where the keyframes are cropped.",
    });
    let reads = json!({"readOnlyHint": true, "openWorldHint": false});
    // These save their images in the capture's own zoom folder.
    let saves = json!({
        "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true,
        "openWorldHint": false,
    });
    json!([
        {
            "name": "list_captures",
            "description": "List the user's screen captures, newest first: id, when, length, what was recorded and what was said.",
            "inputSchema": {"type": "object", "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 20},
            }},
            "annotations": reads,
        },
        {
            "name": "get_capture",
            "description": "Read a screen capture: a summary of what was said, drawn, clicked and typed, and a contact sheet of its numbered keyframes. Start here.",
            "inputSchema": {"type": "object", "properties": {"id": id}},
            "annotations": reads,
        },
        {
            "name": "zoom_capture",
            "description": "Look closely at one moment: a numbered sheet of frames around a time, a phrase that was said, or a mark. Use it for motion, for what happens between keyframes, and to see what a mark points at. Pass `at` or `mark`.",
            "inputSchema": {"type": "object", "properties": {
                "id": id,
                "at": {"type": "string", "description": "A time (`0:21`, `21.5`) or words from the narration."},
                "mark": {"type": "string", "description": "A mark: its number in the summary (`2`), `pin 3`, or its id (`m2`)."},
                "keyframe": {"type": "integer", "description": "The keyframe the mark's number counts on, when several have it."},
                "span": {"type": "number", "default": 2, "description": "Seconds to cover: a quarter before the moment, the rest after."},
                "frames": {"type": "integer", "minimum": 1, "maximum": MAX_CELLS, "default": DEFAULT_FRAMES, "description": "Frames on the sheet. Fewer are larger."},
                "full": full,
            }},
            "annotations": saves,
        },
        {
            "name": "get_capture_frames",
            "description": format!("Get single frames, larger than on a sheet: keyframes by number, or every frame of a time range. Shows at most {MAX_REPLY_FRAMES} images and gives the paths of all."),
            "inputSchema": {"type": "object", "properties": {
                "id": id,
                "keyframes": {"type": "array", "items": {"type": "integer"}, "description": "Keyframe numbers, such as [3] for #3."},
                "from": {"type": "string", "description": "Start time (`0:04`)."},
                "to": {"type": "string", "description": "End time (`0:06`). Defaults to `from`, for one frame."},
                "fps": {"type": "integer", "minimum": 1, "maximum": 240, "default": 4},
                "full": full,
            }},
            "annotations": saves,
        },
    ])
}

/// A tool's arguments. Models send numbers as strings and the reverse, and
/// null for what they leave out.
struct Arguments(Map<String, Value>);

impl Arguments {
    fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name).filter(|value| !value.is_null())
    }

    fn text(&self, name: &str) -> Result<Option<String>> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(Value::Number(number)) => Ok(Some(number.to_string())),
            Some(_) => bail!("{name} must be text"),
        }
    }

    fn number(&self, name: &str) -> Result<Option<f64>> {
        self.text(name)?
            .map(|text| text.trim().parse())
            .transpose()
            .with_context(|| format!("{name} must be a number"))
    }

    fn count(&self, name: &str) -> Result<Option<usize>> {
        self.number(name)?
            .map(|number| {
                ensure!(
                    number.fract() == 0.0 && (0.0..=1e6).contains(&number),
                    "{name} must be a whole number"
                );
                Ok(number as usize)
            })
            .transpose()
    }

    fn flag(&self, name: &str) -> Result<bool> {
        match self.get(name) {
            None => Ok(false),
            Some(Value::Bool(on)) => Ok(*on),
            Some(Value::String(text)) if text == "true" => Ok(true),
            Some(Value::String(text)) if text == "false" => Ok(false),
            Some(_) => bail!("{name} must be true or false"),
        }
    }

    fn capture(&self, library: &Library) -> Result<Bundle> {
        library.by_id(self.text("id")?.as_deref().unwrap_or("latest"))
    }
}

fn text(text: String) -> Value {
    json!({"type": "text", "text": text})
}

/// Images as reply content, scaled down together until each and all of them
/// are small enough to send.
fn images(pictures: &[Frame]) -> Result<Vec<Value>> {
    let mut edge = MODEL_MAX_EDGE;
    loop {
        let encoded: Vec<Vec<u8>> = pictures
            .iter()
            .map(|picture| encode_png(&fitted(picture, edge)))
            .collect::<Result<_>>()?;
        let fits = encoded.iter().all(|png| png.len() <= MAX_IMAGE_BYTES)
            && encoded.iter().map(Vec::len).sum::<usize>() <= MAX_REPLY_BYTES;
        if fits || edge < 200 {
            return Ok(encoded
                .iter()
                .map(|png| {
                    json!({"type": "image", "data": STANDARD.encode(png), "mimeType": "image/png"})
                })
                .collect());
        }
        edge = edge * 4 / 5;
    }
}

fn read_png(path: &Path) -> Result<Frame> {
    let bytes =
        std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    decode_png(&bytes)
}

fn list_captures(library: &Library, arguments: &Arguments) -> Result<Vec<Value>> {
    let limit = arguments.count("limit")?.unwrap_or(20).clamp(1, 100);
    let lines: Vec<String> = library
        .captures()
        .take(limit)
        .map(|bundle| listing_line(&bundle))
        .collect();
    Ok(vec![text(if lines.is_empty() {
        "There are no captures yet.".into()
    } else {
        lines.join("\n")
    })])
}

fn get_capture(library: &Library, arguments: &Arguments) -> Result<Vec<Value>> {
    let bundle = arguments.capture(library)?;
    let annotation = &bundle.annotation;
    let mut content = vec![text(agent_text(annotation, &bundle.dir))];
    if !annotation.contact_sheet.is_empty() {
        match bundle.image(&annotation.contact_sheet) {
            Ok(sheet) => content.extend(images(&[sheet])?),
            Err(error) => content.push(text(format!(
                "The contact sheet could not be read: {error:#}"
            ))),
        }
    }
    Ok(content)
}

fn zoom_capture(library: &Library, movie: &dyn Movie, arguments: &Arguments) -> Result<Vec<Value>> {
    let bundle = arguments.capture(library)?;
    let (at, mark) = (arguments.text("at")?, arguments.text("mark")?);
    let focus = match (&at, &mark) {
        (Some(at), None) => Focus::At(at),
        (None, Some(mark)) => Focus::Mark(mark, arguments.count("keyframe")?),
        _ => bail!("pass either `at` or `mark`"),
    };
    let options = ZoomOptions {
        span_ms: span_ms(arguments.number("span")?.unwrap_or(2.0))?,
        frames: arguments.count("frames")?.unwrap_or(DEFAULT_FRAMES),
        full: arguments.flag("full")?,
    };
    let sheet = zoom(&bundle, movie, focus, options)?;
    let mut content = vec![text(sheet.text())];
    content.extend(images(&[read_png(&sheet.path)?])?);
    Ok(content)
}

fn get_capture_frames(
    library: &Library,
    movie: &dyn Movie,
    arguments: &Arguments,
) -> Result<Vec<Value>> {
    let bundle = arguments.capture(library)?;
    let full = arguments.flag("full")?;
    let found: Vec<(String, PathBuf)> = match (arguments.get("keyframes"), arguments.text("from")?)
    {
        (Some(numbers), None) => keyframes(&bundle, numbers, full)?,
        (None, Some(from)) => {
            let from_ms = clock("from", &from)?;
            let to_ms = match arguments.text("to")? {
                Some(to) => clock("to", &to)?,
                None => from_ms,
            };
            let fps = arguments.count("fps")?.unwrap_or(4) as u32;
            crate::capture::bundle::frames(&bundle, movie, from_ms, to_ms, fps)?
                .frames
                .into_iter()
                .map(|(t, path)| (format!("{}.{:03}", format_clock(t), t % 1_000), path))
                .collect()
        }
        _ => bail!("pass either `keyframes` or a time range with `from` and `to`"),
    };
    ensure!(!found.is_empty(), "there are no frames in that range");
    let shown = found.len().min(MAX_REPLY_FRAMES);
    let mut lines: Vec<String> = found
        .iter()
        .map(|(name, path)| format!("{name}: {}", path.display()))
        .collect();
    if shown < found.len() {
        lines.push(format!(
            "The first {shown} of {} are shown; open the others by path or ask for a shorter range.",
            found.len()
        ));
    }
    let pictures = found[..shown]
        .iter()
        .map(|(_, path)| read_png(path))
        .collect::<Result<Vec<_>>>()?;
    let mut content = vec![text(lines.join("\n"))];
    content.extend(images(&pictures)?);
    Ok(content)
}

fn keyframes(bundle: &Bundle, numbers: &Value, full: bool) -> Result<Vec<(String, PathBuf)>> {
    let numbers = match numbers {
        Value::Array(numbers) => numbers.clone(),
        one => vec![one.clone()],
    };
    numbers
        .iter()
        .map(|number| {
            let keyframe = number
                .as_u64()
                .or_else(|| number.as_str()?.trim_start_matches('#').parse().ok())
                .and_then(|number| {
                    bundle
                        .annotation
                        .keyframes
                        .iter()
                        .find(|keyframe| keyframe.index as u64 == number)
                })
                .with_context(|| format!("this capture has no keyframe {number}"))?;
            let file = if full && keyframe.crop.is_some() {
                keyframe.file.replacen("frames/", "frames-full/", 1)
            } else {
                keyframe.file.clone()
            };
            Ok((
                format!("#{} ({})", keyframe.index, format_clock(keyframe.t)),
                bundle.file(&file)?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::bundle::fixture;

    /// Sends lines to a server and gives back every line it wrote.
    fn exchange(library: &Library, messages: &[Value]) -> Vec<Value> {
        let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
        raw_exchange(library, &input)
    }

    fn raw_exchange(library: &Library, input: &str) -> Vec<Value> {
        let mut output = Vec::new();
        serve(library, &fixture::Screen, input.as_bytes(), &mut output).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn call(library: &Library, name: &str, arguments: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let replies = exchange(library, &[request]);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], 9);
        replies[0]["result"].clone()
    }

    fn picture(content: &Value) -> Frame {
        assert_eq!(content["type"], "image", "{content}");
        assert_eq!(content["mimeType"], "image/png");
        let png = STANDARD.decode(content["data"].as_str().unwrap()).unwrap();
        assert!(png.len() <= MAX_IMAGE_BYTES);
        let frame = decode_png(&png).unwrap();
        assert!(frame.width.max(frame.height) <= MODEL_MAX_EDGE);
        frame
    }

    #[test]
    fn a_client_initializes_then_lists_tools() {
        let (_root, library, _) = fixture::library();
        let replies = exchange(
            &library,
            &[
                json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                    "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}}}),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                json!({"jsonrpc": "2.0", "id": "a", "method": "ping"}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            ],
        );
        assert_eq!(replies.len(), 3, "a notification gets no reply");
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(
            replies[0]["result"]["serverInfo"]["name"],
            "dictator-capture"
        );
        assert_eq!(
            replies[1],
            json!({"jsonrpc": "2.0", "id": "a", "result": {}})
        );
        let tools = replies[2]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "list_captures",
                "get_capture",
                "zoom_capture",
                "get_capture_frames"
            ]
        );
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object");
            let schema = tool["inputSchema"].to_string();
            assert!(
                !schema.contains("path"),
                "tools take ids, not paths: {schema}"
            );
        }
    }

    #[test]
    fn bad_messages_get_protocol_errors_and_the_server_goes_on() {
        let (_root, library, _) = fixture::library();
        let replies = raw_exchange(
            &library,
            concat!(
                "{oops\n",
                "\n",
                "[]\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rm"}}"#,
                "\r\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
            ),
        );
        let codes: Vec<i64> = replies
            .iter()
            .filter_map(|reply| reply["error"]["code"].as_i64())
            .collect();
        assert_eq!(
            codes,
            [
                PARSE_ERROR,
                INVALID_REQUEST,
                METHOD_NOT_FOUND,
                INVALID_PARAMS
            ]
        );
        assert_eq!(replies.len(), 5);
        assert_eq!(replies[4]["result"]["protocolVersion"], VERSIONS[0]);
    }

    #[test]
    fn a_capture_comes_with_its_summary_and_contact_sheet() {
        let (_root, library, dir) = fixture::library();
        let list = call(&library, "list_captures", json!({}));
        let line = list["content"][0]["text"].as_str().unwrap();
        let id = line.split(' ').next().unwrap();

        let result = call(&library, "get_capture", json!({"id": id}));
        assert_eq!(result["isError"], false);
        let summary = result["content"][0]["text"].as_str().unwrap();
        assert!(summary.starts_with("[dictator-capture 0:12"), "{summary}");
        assert!(summary.contains("✎② 0:03 drew an arrow from"), "{summary}");
        let dir = dir.canonicalize().unwrap();
        assert!(summary.contains(&format!("{}/contact-sheet.png", dir.display())));
        assert!(picture(&result["content"][1]).width > 900);
    }

    #[test]
    fn zoom_takes_loosely_typed_arguments_and_returns_the_sheet() {
        let (_root, library, _) = fixture::library();
        let result = call(
            &library,
            "zoom_capture",
            json!({"id": "latest", "at": 3.5, "frames": "4", "span": 1, "mark": null}),
        );
        assert_eq!(result["isError"], false, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("0:03.250 → 0:04.250, 4 frames"), "{text}");
        let path = text.lines().next().unwrap();
        assert!(Path::new(path).is_file(), "{path}");
        picture(&result["content"][1]);
    }

    #[test]
    fn frames_come_by_keyframe_or_range_and_long_ranges_are_cut() {
        let (_root, library, _) = fixture::library();
        let cropped = call(&library, "get_capture_frames", json!({"keyframes": [4]}));
        let full = call(
            &library,
            "get_capture_frames",
            json!({"keyframes": 4, "full": true}),
        );
        let (cropped, full) = (
            picture(&cropped["content"][1]),
            picture(&full["content"][1]),
        );
        let (width, height) = fixture::size();
        assert_eq!((full.width, full.height), (width, height));
        assert!(cropped.width < width && cropped.height < height);

        let one = call(&library, "get_capture_frames", json!({"from": "0:02"}));
        assert_eq!(one["content"].as_array().unwrap().len(), 2);

        let many = call(
            &library,
            "get_capture_frames",
            json!({"from": "0:01", "to": "0:03", "fps": 5}),
        );
        let content = many["content"].as_array().unwrap();
        assert_eq!(content.len(), 1 + MAX_REPLY_FRAMES);
        let text = content[0]["text"].as_str().unwrap();
        assert_eq!(text.lines().count(), 12, "{text}");
        assert!(text.contains("first 8 of 11"), "{text}");
    }

    #[test]
    fn a_failed_call_tells_the_model_why_and_paths_are_refused() {
        let (_root, library, dir) = fixture::library();
        for (name, arguments, why) in [
            ("get_capture", json!({"id": dir}), "is not a capture id"),
            ("get_capture", json!({"id": "../x"}), "is not a capture id"),
            (
                "get_capture",
                json!({"id": "123"}),
                "there is no capture 123",
            ),
            ("zoom_capture", json!({}), "pass either"),
            ("zoom_capture", json!({"at": "9:59"}), "past the end"),
            (
                "zoom_capture",
                json!({"at": "0:01", "frames": 0.5}),
                "whole number",
            ),
            (
                "get_capture_frames",
                json!({"keyframes": [77]}),
                "no keyframe 77",
            ),
            ("get_capture_frames", json!({}), "pass either"),
        ] {
            let result = call(&library, name, arguments);
            assert_eq!(result["isError"], true, "{result}");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(why), "{text}");
        }
    }

    #[test]
    fn arguments_that_are_not_an_object_are_refused() {
        let (_root, library, _) = fixture::library();
        let call = |params: Value| {
            let request =
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
            exchange(&library, &[request]).remove(0)
        };
        for arguments in [json!("latest"), json!(["latest"]), json!(7), json!(false)] {
            let reply = call(json!({"name": "get_capture", "arguments": arguments}));
            assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{arguments}");
        }
        for params in [
            json!({"name": "get_capture"}),
            json!({"name": "get_capture", "arguments": null}),
        ] {
            assert_eq!(call(params)["result"]["isError"], false);
        }
    }

    #[test]
    fn nothing_outside_the_library_can_be_reached() {
        let (root, library, dir) = fixture::library();
        let id = library.latest().unwrap().annotation.id;
        let outside = root.path().join("outside.capture");
        std::fs::rename(&dir, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &dir).unwrap();
        for id in [id.as_str(), "latest"] {
            for (name, arguments) in [
                ("get_capture", json!({"id": id})),
                ("zoom_capture", json!({"id": id, "at": "0:01"})),
                ("get_capture_frames", json!({"id": id, "keyframes": [1]})),
            ] {
                let result = call(&library, name, arguments);
                assert_eq!(result["isError"], true, "{name} {id}");
            }
        }
        let list = call(&library, "list_captures", json!({}));
        assert_eq!(list["content"][0]["text"], "There are no captures yet.");
    }

    #[test]
    fn noisy_images_shrink_until_they_can_be_sent() {
        let mut seed = 1_u32;
        let noise = (0..1_500 * 1_500 * 4).map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        });
        let noise = Frame {
            t: 0,
            width: 1_500,
            height: 1_500,
            rgba: std::sync::Arc::new(noise.collect()),
        };
        let content = images(std::slice::from_ref(&noise)).unwrap();
        assert!(picture(&content[0]).width < 1_500);
    }
}
