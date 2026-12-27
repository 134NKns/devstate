Handoff between agents or harnesses (Claude Code, Codex, OpenCode, others). The receiver has no chat history: the task must stand alone.
Send: checkpoint ID --revision REV --summary '[open] <state>' --next 'HANDOFF to <name|any>: read notes' --phase <plan|implement|review> --notes '<packet>'
Packet, only lines that apply:
from: harness/model
goal: one outcome
done: checkable criteria
scope: may edit / must not touch
files: path:line, why it matters
found: facts already verified, with evidence
ruled_out: tried or rejected, why
open: unknowns, risks
--notes replaces all notes: carry forward what still holds. Point to files instead of pasting them.
Receive: resume lists waiting work in task or handoffs (newest 3), no ID needed. If one is for you and fits your request, run task ID --section notes, then claim BEFORE working: checkpoint ID --revision REV --summary '[owner: name] <state>' --next '<first step>' --owner <name, unique per session>. Pass the same --owner on every later checkpoint/close; others are rejected. A conflict or 'owned by' error means stop and ask the user (--takeover only with their approval). Trust found/ruled_out unless code disagrees.
Return: same send form, back to the sender or a reviewer. The receiver does not close; whoever checks the done criteria closes.
Parallel work: claim one task each before editing, check resume owned first, keep scope files disjoint (one git worktree each). A HANDOFF next releases ownership.
Focus is not needed; do not take over another task's focus.
Linked worktrees share the main worktree's board (pass your own worktree as --root); verify and close from the tree that holds the change. task ID shows the sender's git_branch/git_head.
