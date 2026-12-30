# The capture service

`dictator-capture serve` is the process behind screen capture. This page is
about running it and about how its parts fit together. `docs/capture.md` is the
contract for the socket, the bundle and the settings.

## Running it

With Home Manager, on a machine with or without the dictation daemon:

```nix
services.dictator = {
  # Written to config.json for whichever of the two is enabled.
  settings.api = { /* providers, as for dictation */ };
  capture = {
    enable = true;
    environmentFile = "/run/agenix/secrets/dictator-env"; # provider keys
    settings = {
      directory = "~/media/recordings";
      meeting_command = [
        "meeting-minutes" "enqueue"
        "--recording" "{recording}"
        "--started-at" "{started_at}"
        "--duration-seconds" "{duration_seconds}"
        "--audio-tracks" "{audio_tracks}"
      ];
    };
  };
};
```

`capture.configFile` names a separate `config.json` when capture should not
share dictation's; put `capture` and `api` in it. With no usable provider,
annotations are built without a transcript and the result says why.

The draw key, clicks and shown keys come from `/dev/input`, so the user has to
be in the `input` group. Without it recordings still work, and
`dictator-capture draw` turns the pen on.

## Keys in niri

```kdl
binds {
    // Choose a region, a window or the whole monitor to annotate.
    Mod+Shift+A { spawn "dictator-capture" "start"; }
    Mod+Shift+W { spawn "dictator-capture" "start" "--target" "window"; }
    Mod+Shift+F { spawn "dictator-capture" "start" "--target" "monitor"; }
    // A plain movie, and a meeting.
    Mod+Shift+R { spawn "dictator-capture" "start" "--preset" "record"; }
    Mod+Shift+M { spawn "dictator-capture" "start" "--preset" "meeting" "--target" "monitor"; }

    Mod+Shift+S { spawn "dictator-capture" "stop"; }
    Mod+Shift+P { spawn "dictator-capture" "toggle-pause"; }
    Mod+Shift+D { spawn "dictator-capture" "draw"; }
    // Stop showing shortcuts in this recording, or show them again.
    Mod+Shift+K { spawn "dictator-capture" "show-keys"; }
    Mod+Shift+X { spawn "dictator-capture" "cancel"; }
}
```

`start` starts the user service when it is installed and not running. The other
commands fail when it is not running. `dictator capture …` runs the same
program.

`cancel` deletes a recording that is still running. Once it has been stopped,
`cancel` only gives up on the bundle and keeps the movie.

## The meeting and publish commands

Both are argument lists, run without a shell. Change them in the app's Settings
(stored in `runtime.json`) or in `config.json`; the next job uses the new one,
with no restart or rebuild. These are replaced inside each argument:

| Placeholder | Value |
|---|---|
| `{recording}` | the movie's path |
| `{title}` | its title |
| `{bundle}` | the bundle's path, or nothing |
| `{started_at}` | when it started, in seconds since 1970, with milliseconds |
| `{duration_seconds}` | its length, rounded |
| `{audio_tracks}` | JSON: `[{"index":0,"role":"mixed","sources":["desktop","microphone"]},…]` |

A program is looked up in `PATH`; a leading `~/` in its name is replaced. It has
5 minutes for a meeting and 30 for publishing. If it fails, the last line of its
error output is shown and the recording stays where it was. Anything it leaves
running in its own process group is ended with it, so a tool that works in the
background should hand over to a service.

A hand-off that failed can be repeated with `dictator-capture meeting`, which
also hands over a recording that was not made as a meeting. When the command was
stopped before it could answer, it may have taken the recording already, so it is
not offered again.

A meeting command may print `{"recording":"/new/path.mp4","job_id":"…"}` when it
moved the file. A publish command prints the link, as `{"url":"…"}` or on a line
of its own, and the link is copied.

## The clipboard

The service sets the clipboard itself, through `ext-data-control-v1`, and hands
out what it copied until something else is copied. Nothing else needs to be
installed for it, and what was copied is gone once the service ends.

`copied` in a result is true only when the compositor has taken the offer. It
has 1.5 seconds for that. A bundle made before there was a `details.zip` gets
one the first time it is copied. A copy that is not ready 7.5 seconds after it
was asked for fails and sets nothing later.

The files never name a path of this machine. A copy fails if its `summary.md`
cannot be brought up to that.

## Locking and sleep

Locking the session or suspending pauses a recording, meetings included. It
stays paused after unlocking until you resume it, and while the session is
locked neither `start` nor `resume` is accepted. The result says that it
happened.

The service follows `LockedHint` on the user's graphical session, which niri
sets for any locker, and logind's `Lock` and `PrepareForSleep` signals. If logind
cannot be followed, recordings that read keys carry a warning.

## After a crash or a restart

Every recording has a folder in `$XDG_STATE_HOME/dictator/capture/` until its
result is safe. It holds what the movie does not: the narration, the ink and the
events, saved every 15 seconds.

- SIGTERM finishes the movie. A bundle that is not ready is built after the next
  start, and a meeting that was not handed over is handed over then.
- After a crash, the movie is repaired and the rest continues from what was
  saved. If the meeting command had already been started, it is not run again.
- A recording that was cancelled stays cancelled, and so does a bundle.
- A movie on a drive that is not there keeps its folder, and is recovered at the
  next start with the drive.
- The overlay, the input and the recorder each have a queue and a deadline for
  every call: 20 seconds; 30 seconds and more for a large movie to be finished;
  and 10 minutes for a bundle without progress. A call that passes its deadline
  hangs for good, so the process ends with status 1. systemd starts it again
  (`Restart=on-failure`), and it recovers.
- A movie that cannot be repaired yet, because the disk is full for example, is
  tried again at every start.
- A movie with nothing to save in it, or whose recovery crashes twice, is given up. The movie stays, and the
  folder keeps an `abandoned.json` that says where it is. The recorded keys and
  the narration are deleted from the folder; the movie still has its sound.
- A folder this version cannot read is deleted after 7 days.

## Fitting the parts together

`capture::service::ports` has one trait per part. `Service::start` runs on its
own threads, so the main thread is free for Rune:

```rust
let (port, inbox) = ui_channel();
let ui = Arc::new(port.clone());
let parts = Parts {
    picker: ui.clone(),
    overlay: ui,
    input: Arc::new(SessionInput),
    recorder, pipeline,
    desktop: Arc::new(SessionDesktop),
};
let service = Service::start(parts, Options::default(), move || port.quit())?;
service.stop_on_signals()?;
run_the_rune_app(inbox); // returns after UiRequest::Quit
service.wait()
```

The Rune app must:

1. Call `inbox.set_waker(waker)` from `AppSpec::setup`.
2. In `poll`, handle `inbox.next()` until it returns `None`.
3. Answer every request that has a `reply`: `Pick` when the user chose or backed
   out (with the target and the whole output's global rectangle), `Clear` when the
   last recording's overlay is off the screen (within 2 seconds), `Show` when the
   overlay is up (within 16 seconds), `Finish` at once with every stroke (within 4
   seconds). Dropping a reply counts as a failure.
4. Close the picker on `StopPicking` and leave the main loop on `Quit`.
5. For the buttons of the toolbar and the card, use
   `ServiceHandle::for_recording(run).send(command)` with the `State::run` that
   the toolbar was drawn for. There may be a card without a `Show`. From `Show`
   until `Finish`, use the handle it was given: `set_drawing(active, pen)` when the overlay starts or stops
   drawing, `set_pointer_taken(taken)` when the pointer goes onto the toolbar or
   leaves it, and `strokes(all)` whenever a stroke is finished, undone or
   cleared. Drawing takes the keyboard as well, the toolbar only the pointer.
   `Draw` is a client's wish or a pause putting the pen down, never an echo of
   `set_drawing`.
6. Read `setup.feed` for the pointer, buttons, shown keys and the draw key, and
   give it the waker. The overlay decides when a held draw key means drawing.
7. Expect `Pause` and `Resume` before the `State` that follows from them, and
   `Pause` before `Show` when the session locked during the start. The clock in
   `setup` is then already paused.
