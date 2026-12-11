# ADR 0090 — an edit names the line it landed on

## Status

Accepted and implemented in `keel-runtime::tools`.

## Context

One live session — the Drydock personal site, rig `coding-live`, 124 turns,
workspace `D:\workspace-new\wwkkyy0325\Drydock` — carries three complaints of
the same shape, in the user's own words:

- turn 42: 「你怎么改动我的首页了 ，给我改回去」
- turn 57: 「你给我改错了，把我首页给我恢复回去，我说的是改keel的首页不是我个人的首页」
- turn 120: 「查看历史，把我的个人页的两个页面回到早先历史…你给我改的全都出问题了」

The cause was structural, not a slipped finger. `src/render.ts` held two
layers in one file: the personal page (`DARK`, `HOME`, `indexHtml`) and the
Keel product page (`PROSE`, `PRODUCT`, `DEMO_CSS`, `DEMO_JS`,
`projectHtml`). Both layers are CSS-and-markup blocks with the same shape and
nearly the same class names. An edit written against one layer matched a
unique snippet — in the other. The repair commit `65135f1` changed 985 lines
of that file to put the personal layer back to its earlier state.

Nothing in the tool call could have caught it. Every successful edit, right
layer or wrong, came back as:

```
edited D:\workspace-new\wwkkyy0325\Drydock\src\render.ts: 1 replacement(s)
```

The count is the same number in both cases, so the result carried no signal
about *where* the replacement went. Over the session the four writing tools
were called 1,712 times: 198 failed outright, and the 1,514 that succeeded
each read like that one.

The failures were a second route to the same place. `snippet not found` — 60
of them, most on `render.ts` and `DESIGN.md` — says only that the text is not in the
file. A model that needs the edit to land shortens the snippet until it
matches, and a shorter snippet matches a different place. That is the same
wrong-region landing, arrived at by retry rather than by mistake.

## Decision

1. `apply_edit` returns, besides the new text and the count, the 1-based line
   each replacement started on.
2. `edit_file` and `multi_edit` name them: `… 1 replacement(s) at line 1203`,
   `… 3 replacement(s) at lines 2, 3, 4`. `apply_edits` qualifies the file:
   `… at render.ts:12, home.ts:40`. The list is capped at six, because a
   `replace_all` over forty places is one fact, not forty.
3. `EditError::Missing` also names the lines where the snippet's first line
   still starts — `; its first line matches at line 340 — read that range and
   retry with the text as it is there` — when that first line is at least six
   characters long and at most four lines match. A shorter opener (`}`, `foo(`)
   starts half the file and earns no hint.

## Consequences

- A wrong-region edit is visible at the moment it lands, to the model that
  wrote it and to the person reading the transcript. The count told nobody
  anything; the line number is something a reader can check against the
  snippet they asked for.
- It does not prevent one. The tool still cannot know which layer was meant —
  a snippet that is unique is a snippet that is unique, and `HOME` and
  `PRODUCT` are the caller's vocabulary, not the tool's. The structural answer
  is what turn 121 did and this ADR does not replace: one page, one file, a
  freeze guard, and a branch per behaviour.
- A failed edit now costs one scan of the file's lines to produce the hint.
  The success path costs nothing: the offsets are already there from the
  match, and `line_of` counts newlines before the one that landed.
- The hint is a hint. A model that ignores it shortens its snippet anyway and
  lands somewhere else; the line number in the *next* result is then the thing
  that shows it.
