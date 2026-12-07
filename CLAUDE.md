@AGENTS.md

## Claude Code

- Talk to the maintainer in Ukrainian; everything written into the repository stays in English.
- Step 4 of the workflow is `/code-review` against `main` (Standards and Spec, with the spec in
  `docs/spec.md`), and step 5 is `/simplify`. Tell their sub-agents that the project uses no formatters.
- Sub-agents and parallel sessions never switch branches in a shared checkout; work that needs its own
  branch gets its own worktree.
- Installing tools or packages needs the maintainer's approval (crates through Cargo for the code under
  work are fine). The maintainer types passwords themselves, in their own terminal; never handle them in
  chat or put them on a command line.
- To read what a probe printed in the maintainer's terminal, use the Terminal panel tools; if the panel
  shows nothing, ask them to paste the output.
- A request from an app (an issue made with the *Request from an app* form, or a brief from an app's
  session) is weighed as SyncKit's maintainer: read `docs/consumers.md` first, restate the request as a
  capability, and say which of the tests in *Changes an app asks for* it passes before designing it. The
  user-level agent `synckit-steward` gives a read-only verdict of this kind; app sessions use it to
  write the issue.
- Edit files with the Edit / Write tools, or with Python scripts written to a file and then run. Inline
  heredocs break on quotes and backslashes in the code.

## Project notes (Obsidian)

The maintainer keeps the project's notes in Ukrainian in the Obsidian vault `myVault`
(`C:\Workspace\Library\Obsidian\myVault`), in `40 Проєкти/ArchResearch/SyncKit/` (a subproject of the
`ArchResearch` umbrella):

- `SyncKit.md` is the overview and the **decisions log** (date, decision, why).
- `SyncKit — концепція модуля.md` is the concept in Ukrainian, with the spike results and the adoption
  plan; where it and `docs/spec.md` differ, the spec is right.
- `Синхронізація в PswManager, Book Reader і SyncServer.md` is the comparison that started the project.
- `Doc/` is a junction to this repository's `docs/`. Never edit the spec through it.
- The folder's own rules are in `40 Проєкти/ArchResearch/SyncKit/AGENTS.md`; the vault's in its root
  `AGENTS.md` (notes are renamed or moved only through Obsidian, never `mv`).

After a decision, a spike or a step of the adoption plan, add a line to the decisions log and update the
concept's plan table.
