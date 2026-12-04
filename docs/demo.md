# Demo GIF — 10 seconds, exact storyboard

This is the shot list that produces `docs/demo.gif`. The README shows no demo
until the file exists: once it is recorded, add
`![Munrel Dictate demo](docs/demo.gif)` under the README's badges.
Record it on a clean macOS user account, with a neutral desktop wallpaper, no
menu bar extras and no notifications.

## Output spec

| | |
|---|---|
| File | `docs/demo.gif` |
| Duration | 10.0 s, no audio |
| Size | 1280 × 800, downscaled to 720 px wide before encoding |
| Frame rate | 15 fps |
| Loop | infinite, first and last frame identical |
| Weight | under 3 MB (gifsicle `-O3 --lossy=80`, or `ffmpeg` palette) |

## Preparation

1. Fresh macOS session, wallpaper set to a plain grey gradient.
2. Do Not Disturb on, notifications cleared.
3. Munrel Dictate launched and signed in, its icon in the menu bar, model
   already loaded (do one warm-up dictation, then quit and relaunch — the first
   launch is slower and would eat the GIF). **Nettoyage Scribe** on.
4. No Munrel Dictate window open: the dictation shows in the notch only.
5. A blank TextEdit document in plain-text mode, cursor blinking, zoomed to
   about 18 pt so the text is legible at 720 px.

## Shot list

| Time | On screen | Action |
|---|---|---|
| 0.0 – 1.0 s | TextEdit, cursor blinking, menu bar with the Munrel Dictate icon | Hold. |
| 1.0 – 1.6 s | Same | Press the dictation shortcut. The notch opens under the menu bar; its waveform moves. |
| 1.6 – 6.0 s | TextEdit, notch recording | Dictate, at normal pace. |
| 6.0 – 6.6 s | TextEdit | Press the shortcut again. The notch shows the transcription, then the cleanup. |
| 6.6 – 9.0 s | TextEdit | The text appears in one paste, already punctuated and cleaned; the notch shows « Collé ». Hold on it. |
| 9.0 – 10.0 s | TextEdit | Return to the exact 0.0 s frame (cursor blinking, notch closed). |

## Exact text to dictate

Say this, verbatim, with the false starts and fillers — the point of the GIF is
that they disappear:

> "So, um, I wanted to say that, uh, the release is, you know, basically ready
> — we just need to, um, finish the notarisation step and then we can ship it
> this week."

Nettoyage Scribe: **on**. What appears in TextEdit:

> "I wanted to say that the release is basically ready — we just need to finish
> the notarisation step and then we can ship it this week."

If the local model produces slightly different wording, **re-record rather than
edit the GIF**: an edited GIF is a false claim. If the output differs only in
the dash or a comma, that is acceptable — the screenshot must come from a real
run.

## Settings to show

Show these; nothing else:

- The notch going *recording → transcribing → cleaning up → pasted*.
- No settings window, no main window, no popover, no account screen, no
  upsell card.

Do not show: a paid feature, a cursor pointed at a button labelled "upgrade",
or any third-party app icon in the dock.

## Encoding

```sh
# from a screen recording (QuickTime, 60 fps) trimmed to 10.0 s
ffmpeg -i raw.mov -vf "fps=15,scale=720:-1:flags=lanczos" -loop 0 docs/demo.gif
gifsicle -O3 --lossy=80 --colors 128 docs/demo.gif -o docs/demo.gif
```

Check the result at 100 % zoom: the text must be readable without squinting.
If it is not, cut the dictation shorter rather than raising the frame rate.

## Re-recording triggers

Re-record the GIF whenever the notch, the Scribe cleanup, or the default
font change — a stale GIF that shows a UI you no longer ship is worse than no
GIF at all.
