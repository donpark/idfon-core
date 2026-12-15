# Marks in a call (`ink`)

People in a 1:1 call can draw on what fills the call's full view: a picture
one of them put up ("Show in Call", [live-control.md](live-control.md)
"Show"), or someone's live video. Both see every mark as it is drawn.
Strokes travel as data, not pixels: each side draws them over its own copy
of the picture, so they stay sharp and in place under each side's own zoom.

## The track

Each side publishes its own marks, whole, on a latest-value track `ink` in
its call broadcast (`crates/iroh-c-ffi/src/ink.rs`), built like the viewer
reports' `rx` track ([media-adaptation.md](media-adaptation.md) item 18).
The broadcast's audience is the call's members only, so is the track's.

- Priority 65: after audio (80) and `rx` (70), ahead of video (60).
- A group per update: a reader that joins late gets the next value whole.
- Published within 66 ms of a change, at most 24 KB a second: a large value
  goes out less often while it changes, so drawing never crowds out video.

The value:

```json
{
  "strokes": [
    {"id": 7, "on": "item:<message key>", "color": 4, "done": true,
     "p": [120, 3000, 130, 2990]}
  ],
  "screen": true
}
```

- `on`: what the stroke is drawn on. `item:<message key>` is a shown
  picture; `video:<endpoint id>` is that person's live video.
- `p`: x, y, x, y, … each 0…4095 across the picture from its top left, as
  it stands upright (a video as the viewer sees it, turned).
- `color`: a palette entry, 0…7. The palette is the apps'
  (`CallInk.palette` in IdfonShared).
- `done`: the finger lifted.
- `screen` (only when true): this side's video is its screen.

What the value holds is what is on screen now. Fading, undo and clearing
are the apps' work: a side sends its marks again without the ones that went.

## Bounds

Marks come from the other side of the call, so `ink::clean` holds every
value to these bounds, on the way out (`media_ink_set`) and on the way in:

| Bound | Value |
| --- | --- |
| Bytes of a value, refused before parsing | 64 KiB |
| Strokes in a value | 48 |
| Points in a stroke | 512 |
| Points in a value | 2048 |
| Bytes of `on` | 300 |

A stroke with no target, an odd or empty point list, or a point past 4095 is
dropped. Past the stroke or point totals, the earliest strokes go (the
newest are the ones being drawn). A color past the palette reads as 0. A
value that breaks a bound loses strokes, never the call.

## C ABI

```c
// Our marks in the call, whole (the value above). 0, 1 unknown call,
// 2 unreadable JSON.
uint8_t media_ink_set(uint64_t call, char const *value);
// The peers' marks: {"version": n, "me": "<our endpoint id>",
// "peers": {"<endpoint id>": value}}, or "" while still those of version
// `since` (0 the first time).
char *media_ink_peers(uint64_t call, uint64_t since);
```

A peer is listed, with no strokes, as soon as its leg opens, and `me` is
set once the call publishes: the app knows which video is whose (the ids a
`video:` target names) before anyone draws.

## How the apps use it

- On a still picture, marks stay until their drawer takes them off (Undo,
  Clear). When the picture comes down, they go.
- On live video, marks point: a drawer's marks on one video fade together
  3 s after their last stroke lifts, and none stays past 10 s.
- A live screen is not drawn on: no app on iOS can draw over another, so
  the sharer would never see the marks. The viewer freezes a frame (it goes
  to the chat as a picture and shows in the call) and draws on that.
- Each side draws in one color: the lower endpoint id takes a light one,
  the other a dark one (`CallInk.color`), so the two always differ in
  lightness.
