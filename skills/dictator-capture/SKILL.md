---
name: dictator-capture
description: Read Dictator screen captures, where someone recorded their screen while talking, clicking and drawing on it. Use whenever a message starts with `[dictator-capture …]`, names or attaches a `.capture` folder, its summary.md, contact-sheet.png or frames/, or when the user says "look at my capture" or refers to something they just recorded or drew. Also use it to list captures, zoom into a moment, or pull frames.
license: MIT
---

# Dictator captures

A capture is someone's screen, voice, clicks, keys and ink, packed into a
`<id>.capture` folder. They sent it to show you something instead of describing
it, so read it closely before you answer, and don't ask them to explain what it
already shows. If something is unclear, zoom in first.

## Look at the images first

The marks and words only make sense on the images. A message can bring a capture
in two ways:

- As files: `summary.md`, `transcript.md` with only what was said,
  `contact-sheet.png` with every keyframe, and
  `details.zip` with the keyframes at full size in `frames/`, and the movie if it
  is small enough. Open the contact sheet, then unpack the zip for whatever is
  too small to read. The capture may be from another machine, so don't look for
  it on yours unless `dictator` is there and knows its id.
- As text with paths on this machine. Open the contact sheet it names.

On the machine it was recorded on, these commands look closer. Take the id from
the `[dictator-capture …]` header, or `latest`, and open the image files they
print:

```sh
dictator capture show latest                    # summary, then where the files are
dictator capture inspect <id> --marks           # one line per mark
dictator capture zoom <id> --at 0:21            # a sheet around a time
dictator capture zoom <id> --at "too small"     # around a phrase
dictator capture zoom <id> --mark 2 --frame 4   # around mark ② of keyframe #4
dictator capture frames <id> --from 0:04 --to 0:06 --fps 4
```

`--json` works with each of them. `dictator-capture …` is the same program.
Without it, read the folder: `contact-sheet.png`,
`frames/frame-NN.png`, `summary.md`, and `annotation.json` for everything.

## Read the summary

```text
- #1 (0:03) “Okay, settings page.”
  ✎① 0:02 circled region x 0.81–0.92, y 0.83–0.93 in red “The save button is tiny,”
  ✎② 0:03 drew an arrow from x 0.80, y 0.80 pointing to x 0.84, y 0.17 in blue “move it up here.”
- #2 (0:06)
  · 0:06 clicked in Firefox (x 0.08, y 0.41) “Then billing opens.”
```

- `#N` is a keyframe: number N in the corner of its tile on the contact sheet,
  and `frames/frame-0N.png`.
- `✎` is a mark, with its colour and shape, and a note when the keyframe can't
  show all of its ink. `①` and `②` tell apart several marks
  on one keyframe and are drawn beside them. A pin has its own number, drawn by
  the person: "pin 3".
- `·` is a click, scroll, key press or window change.
- The quote after an item is what was said from then on, so "this" and "here"
  mean the mark on the same line.
- Positions are fractions of the recorded area from its top left.

Ink fades about a second after it is drawn; a later frame without it is not a
change of mind. Speech recognition mishears names and code, so trust the screen
when the two disagree. When frames are cropped, `frames-full/` has the whole
picture and `--full` zooms without the crop. Cells on a zoom sheet are numbered
from 1 and are not keyframe numbers.

Name moments the way the summary does, as in "#3 (0:10)", so the person can find
them. `zoom` and `frames` write only into the capture's `zoom/` folder; leave
everything else in it alone.
