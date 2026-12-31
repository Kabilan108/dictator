# Screen capture and annotation

`dictator-capture` records the screen, narration, ink, clicks and keys, and
turns an annotated recording into a bundle a coding agent can read. It replaces
omarecord, `stillsuit-recorder` and `gpu-screen-recorder`.

The analysis and bundle code is ported from Scrawl (Hex's `crates/capture` and
`crates/router`, MIT, revision `cf8a0e942ea6f0b1166094db5d47cf6817770601`).
Ported files keep an attribution line and `LICENSE` keeps the notice.

## Decisions

- One separate process, `dictator-capture`, in this repository. It never needs
  the dictation daemon, and neither process can block the other.
- No external recorder. Dictator captures frames itself through
  `ext-image-copy-capture-v1` and encodes with NVENC (sietch), VA-API
  (jacurutu) or x264. FFmpeg's libraries do encoding and muxing.
- Presets: `annotate` (bundle at the end), `record` (a movie), `meeting` (a
  movie handed to the configured meeting command).
- Targets: `region`, `window`, `monitor`. Full pixel size, never downscaled.
- What the overlay draws (ink, click ripples, keys) is on screen, so it is in
  the movie. The pipeline must not draw ink on keyframes again.
- Tools and their keys: Q pen, W numbered pin, A arrow, R rectangle, Z (or
  Ctrl+Z) undo, C clear, 1 red, 2 yellow, 3 green, 4 blue, 5 white. Escape puts
  the pen away. `capture.drawing_keys` changes any of them but Escape. Every
  stroke records its tool and colour. Shape guessing applies to pen strokes only.
- The draw key is Left Alt unless `capture.draw_key` names another: one hand on
  the mouse, the other on the left of the keyboard.
- Ink holds 650 ms after the pointer lifts, then fades over 650 ms.
  `capture.ink_hold_ms` changes the hold, from 250 ms to 30 seconds. A recording keeps the
  hold it began with, which the analysis needs too. There is no option to keep
  ink for good. A pin's number keeps counting up through the recording.
- Drawing: hold the draw key past 250 ms and move, or toggle the pen. The
  overlay takes the pointer only while drawing.
- Key display has three modes: `off`, `shortcuts` (chords and named keys, the
  default) and `all` (typed text too). `all` can show passwords, so it is
  chosen per recording, never remembered, and the toolbar's keyboard button has
  the warning colour while it is on.
- The mode can change during a recording (`show_keys`). A key counts only under
  the mode in force from its press to the moment it is decided: one that was
  down or undecided at the change never shows, in either direction. A change
  counts from when `show_keys` arrives, and until it is made or refused no key
  shows at all.
- Shown keys are at the bottom left of the recorded area, whatever it is. They
  keep clear of the toolbar and of the dictation island with its transcript,
  whether or not those are there: long text is cut short of them, and where not
  even a shortcut fits beside them the keys move up over them. They stay in one
  place for a whole recording. `capture::labels` works that place out for the
  overlay and for the analysis, which takes nothing else there for a label.
- Key events the mode does not show are dropped in memory. They are never
  logged or written to a bundle. `Event` and `Session` can hold shown text, so
  never print them with `{:?}`.
- Keys are read with the keymap niri itself announces. While that is not known,
  while there is more than one seat, and in a layout where the draw key types
  something, shortcuts or the draw key are off.
- Right before a shortcut shows, niri has to answer that no newer keymap is on
  its way, and the keyboards have to say that its modifiers are down, or were
  until a release that was heard. Without that within 250 ms it does not show.
- One limit is accepted: niri can stop counting a modifier that is still held
  down, when a program with a virtual keyboard clears it, or when the keymap
  changes and the same key goes down on a second keyboard. A letter typed while
  Ctrl, Alt or Super stays down then shows as a shortcut. Ordinary typing holds
  none of them, so it cannot get out this way.
- Locking the session or suspending pauses the recording, so nothing typed at a
  lock screen is ever read into a capture.
- Niri only for windows and outputs.

## The bottom of the screen

The toolbar while recording, the progress while processing and the card at the
end are one thing in one place: centred above the bottom edge of the recorded
output, where the dictation island goes. It never moves for the recorded area.

- It is its own layer surface with the namespace `dictator-capture-toolbar`, so
  that niri (26.12 and later) can hide it from recordings with
  `layer-rule { match namespace="^dictator-capture-toolbar$"; block-out-from
  "screen-capture" kind="hide"; }`. Ink, click rings, shown keys and the border
  stay on `dictator-capture` and are recorded. Without the rule the toolbar is
  in the movie when it is over the recorded area; nothing tries to detect that.
- When its surface is lost, as with an unplugged output, it comes back on a
  connected one. It is tried a few times, and again once something changes.
- Once a bar is there, no button in it moves or changes its size, whatever is
  pressed or happens. A width that depends on words has room for the longest.
- It is 40 points tall and sits 28 points above the edge. Only a card with a
  second line is taller, up to 64 points. While `toolbar`
  is true in the state, the dictation island moves up, 20 points clear of the bar
  and 12 clear of the tallest card. The island may be in the movie.
- `toolbar` in every state says whether something is there. It is true from
  `recording` until the recording is dismissed, except for a meeting, which has
  no toolbar, progress or finished card: it is paused and stopped from Stillsuit
  or the command line. A meeting does get the card when it failed, its hand-off
  failed, or its result has a warning.
- At rest it holds a bin, the time, a pen, the keyboard button, pause and stop.
  The pen button turns drawing on and off. While drawing is on, by the button or
  the draw key, the tools and colours are out to the right of the bar, which
  stays where it is. On a narrow output the colours give way, then the tools.
- Discarding takes two presses that are not a double click: the first turns the
  bin into a red check and the time into "Discard?", for 3 seconds. The bin is at
  the other end from stop.
- While an annotation is built, a button in the bin's place gives up on it and
  keeps the movie. It asks the same way, with "Skip?" in place of the step.
- Every button without words says what it does, and its key, in a label over it
  when the pointer rests on it, and says the same to a screen reader.
- A press does what the button showed when the pointer went down on it, once, or
  nothing, whatever changes before the pointer is up. It is done on the release,
  except for hiding keys, which cannot wait. A double click is told by when the
  pointer went down both times.
- A command from the toolbar or a card is for the recording it was drawn for,
  and is refused once that is over.
- A keyboard button turns shown shortcuts on and off for the rest of the
  recording. Typed text can only be chosen at the start: from `all` the button
  goes to `off`, and from there to `shortcuts`.
- The card offers what `actions` allows: copy, play, open folder,
  share link, and trying a failed hand-off to the meeting command again. The
  buttons in its row are those it came with. What
  went wrong or goes on with it is said over its row. It leaves 10 seconds after
  the last change since it can be seen, but not while the pointer is on it, a
  job runs, or a job has failed. A press that came in time goes before that. The
  service decides that last part, and then
  dismisses the recording; the close button always does.
- Stillsuit only starts recordings and shows meeting progress. It opens nothing
  by itself when a recording ends.

## Clock

Every timestamp source reports `CLOCK_MONOTONIC` nanoseconds. "Capture time" is
milliseconds since the first recorded frame with paused spans removed;
`capture::clock::CaptureClock` is the only converter. The movie, the narration
and every event in a bundle use capture time. Events inside a pause are dropped.

## Socket

`$XDG_RUNTIME_DIR/dictator/capture.sock`, mode 0600, newline-delimited JSON,
any number of clients. Types are in `src/capture/protocol.rs`.

The service sends a full `state` message on connect and after every change.
Clients never derive state: `elapsed_ms` arrives once a second while recording,
and `actions` lists exactly the commands that would be accepted now.

```json
{"type":"state","phase":"recording","preset":"annotate","title":"2026.12.24-19.30.00","label":"DP-1 1280×720","output":"DP-1","elapsed_ms":4000,"microphone":true,"desktop_audio":false,"keys":"shortcuts","drawing":false,"actions":["pause","stop","cancel","draw"]}
```

Phases: `idle`, `selecting`, `recording`, `paused`, `processing`, `done`,
`error`. `processing` carries `progress` (`step`, optional `fraction`). `done`
carries `result` (paths, size, duration, whether the clipboard was set) and any
running or finished `job` (publish, meeting). A failed job never loses
the recording.

After `dismiss`, `idle` carries `last`: the finished recording's `result`, until
the next recording ends or the service does. `copy`, `open` and `open_folder`
still work on it and are listed in `actions`. Starting puts a finished recording
aside as `dismiss` does, and one that is cancelled, fails or leaves nothing does
not take its place.

`idle` carries `error` as well when the last recording left nothing because it
was paused from beginning to end. That is an ending, not a failure; the next
`start` clears it.

Commands are one object with an optional `id`, answered by
`{"type":"reply","id":…,"ok":true}` or `"ok":false` with `error`:

| `cmd` | Fields |
|---|---|
| `start` | `preset`, `target`, optional `output`, `title`, `microphone`, `desktop_audio`, `keys` |
| `stop` | optional `meeting`: hand the recording to the meeting command whatever its preset |
| `pause`, `resume`, `toggle_pause`, `cancel`, `dismiss` | |
| `draw` | optional `on` (toggles without it) |
| `rename` | `title` |
| `show_keys` | `keys`: `off` or `shortcuts`, for this recording only; `all` is refused |
| `publish`, `copy`, `open`, `open_folder` | |
| `meeting` | |

`defaults` in every state says what a `start` that leaves fields out would use, so
a client can show its switches without knowing the rules. Audio defaults: `annotate` microphone on, desktop off; `record` both off;
`meeting` both on. A missing `output` is the focused one.

`actions` lists no aliases: `toggle_pause` is accepted whenever `pause` or
`resume` is listed.

`meeting` hands a finished recording to the meeting command, whatever it was
recorded as, and again after a hand-off failed. It is not offered once a hand-off
succeeded, or while nobody can say whether one did: the command ran out of time
or was killed, or the service crashed during it. A recording without sound is
never handed over: it is kept, with a warning that says so.

## CLI

One binary, `dictator-capture`, built with the `gui` and `capture` features.
`dictator capture …` runs it with the same arguments, so the dictation binary
links neither FFmpeg nor Wayland.

`dictator-capture serve` is the process. `start`, `pause`, `resume`, `stop`,
`cancel`, `draw`, `status` and the other commands speak the socket. These work
with no service running: `list`, `show`, `inspect [--marks] [--json]`,
`zoom --at|--mark`, `frames --from --to`, `skill` and `mcp`.

## Bundle

`$XDG_DATA_HOME/dictator/captures/<unix-ms>-<random>.capture/`, mode 0700,
files 0600:

```text
annotation.json     {"formatVersion":1,"annotation":{…}}, renamed into place last
summary.md          what was said and done, for an agent anywhere
contact-sheet.png   every keyframe in order, numbered
transcript.md       only what was said, when anything was
details.zip         frames/ and, up to 40 MB, recording.mp4, for the clipboard
frames/             keyframes, cropped when auto-crop applies
frames-full/        uncropped keyframes, only when cropped
recording.mp4
audio.wav           16 kHz mono narration
```

Field names follow Hex's format so its readers and skill text carry over.
Dictator adds `tool` and `color` to strokes and marks, and `keys` events.
An optional `actionT` on a keyframe is the time of the action it was picked to
show; readers fall back to nearby times when it is missing.

## What an agent gets

Hex posts one prompt to OpenCode's HTTP API: the summary text, the contact
sheet inline as an image, and the bundle path. Dictator must match that:

- Clipboard, set when the bundle is ready and again by `copy`: one offer with two
  forms. `text/uri-list` has four files, which a chat uploads to whatever
  machine it runs on: `summary.md`, `transcript.md` (only what was said, with a
  time for each part; left out when nothing was), `contact-sheet.png` and
  `details.zip` (every
  keyframe, and the movie when it is at most 40 MB). `text/plain` has the
  summary and where those files are on this machine, for a terminal. A browser
  that takes the files does not see the text. The summary in the files names
  only what is in them, never a path on this machine.
- A plain movie copies the movie's file and its path the same way.
- MCP over stdio (`dictator-capture mcp`), which is optional and which no text an
  agent gets mentions: `list_captures`, `get_capture`
  (summary and contact sheet as image content), `zoom_capture` (a sheet around
  a time, phrase or mark, as image content), `get_capture_frames`.
- A skill that says how to read a bundle, with a CLI fallback.

## Configuration

`capture` in `config.json`, every field optional. The desktop app stores
changes under `capture` in `runtime.json`, as cleanup does.

```json
{"capture":{"directory":"~/media/recordings","draw_key":"leftalt","drawing_keys":{"pen":"q","pin":"w"},"ink_hold_ms":650,"keys":"shortcuts","fps":60,
"meeting_command":["meeting-minutes","enqueue","--recording","{recording}","--started-at","{started_at}","--duration-seconds","{duration_seconds}","--audio-tracks","{audio_tracks}"],
"publish_command":["publish-helper","{recording}"]}}
```

Commands are argument arrays, run without a shell, with placeholders replaced
inside each argument. A meeting command may print `{"recording":…,"job_id":…}`.
Transcription uses the active provider and asks for word timestamps, retrying
without them if the provider refuses.

## Audio

Microphone and desktop audio are separate `parec` streams. PipeWire lets any
number of clients read one source, so dictating during a capture works; both
use the microphone `audio::devices` selects. Meeting movies keep three tracks:
mix, desktop, microphone.

## Ownership

| Path | Slice |
|---|---|
| `src/capture/{model,protocol,clock}.rs` | lead; ask before changing |
| `src/capture/recorder/` | recorder |
| `src/capture/input/` | input |
| `src/gui/capture/overlay/` | overlay |
| `src/gui/capture/picker/` | picker |
| `src/capture/service/`, `src/capture/config.rs`, CLI control commands, Nix module | service |
| `src/capture/analysis/` | analysis |
| `src/capture/bundle/`, `src/capture/agent/`, `skills/` | bundle |
| `packages/stillsuit-shell` in dotfiles | panel |
