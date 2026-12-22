# Marks in a call (`ink`)

People in a 1:1 call can draw over the call. Both see every mark as it is
drawn. Strokes travel as data, not pixels, so they stay sharp.

Think of a pane of glass the two share, over each one's call screen. Each
stroke names the tool that drew it. The first tool, `pen`, writes on that
glass: a mark stays where it was drawn whatever moves under it (the camera
turning, a zoom, a swap), and it fades. Tools that hold to what is shown (a spot on a picture, a thing in
the video) can come later as new tool names, without changing the track.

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
    {"id": 7, "tool": "pen", "color": 4, "done": true,
     "p": [120, 3000, 130, 2990]}
  ],
  "size": [393, 852],
  "screen": true
}
```

- `tool`: what drew the stroke. Core carries any tool name; an app skips a
  tool it doesn't know, so a newer app's tool never draws wrong on an older
  one.
- `p`: x, y, x, y, … each 0…4095. For `pen`, across the drawer's call
  screen from its top left.
- `color`: a palette entry, 0…7. The palette is the apps'
  (`CallInk.palette` in IdfonShared).
- `done`: the finger lifted.
- `size`: the drawer's call screen in points. A viewer fits that shape into
  its own screen (centered), so writing keeps its shape between an iPhone
  and a Mac window.
- `screen` (only when true): this side's video is its screen.

What the value holds is what is on screen now. Fading is the apps' work: a
side sends its marks again without the ones that went.

## Bounds

Marks come from the other side of the call, so `ink::clean` holds every
value to these bounds, on the way out (`media_ink_set`) and on the way in:

| Bound | Value |
| --- | --- |
| Bytes of a value, refused before parsing | 64 KiB |
| Strokes in a value | 48 |
| Points in a stroke | 512 |
| Points in a value | 2048 |
| Bytes of `tool` | 1…32 |
| Each side of `size` | 1…8192 |

A stroke with no tool, an odd or empty point list, or a point past 4095 is
dropped. Past the stroke or point totals, the earliest strokes go (the
newest are the ones being drawn). A color past the palette reads as 0, and
a `size` out of bounds goes. A value that breaks a bound loses strokes,
never the call.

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
set once the call publishes: the apps assign a color from the two ids to
whoever hasn't picked one, before anyone draws.

## How the apps use it

- `pen` marks fade: a drawer's burst fades together 3 s after its last
  stroke lifts, however long the writing took (`CallInk.fadeAfter`).
- Each person picks the color they draw in, from the palette. Until they
  do, the call assigns one: the lower endpoint id takes a light one, the
  other a dark one (`CallInk.color`). Two people may pick the same color.
  A viewer draws each stroke in the `color` it carries and works nothing
  out from the ids.
- No one draws while the other side's video is its screen: the sharer is
  in another app, and iOS lets no app draw over another.
