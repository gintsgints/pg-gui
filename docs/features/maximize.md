# Maximizing a pane

The editor or the results panel can take the whole window, hiding every
other panel, and give it back exactly as it was.

- **`cmd-shift-m`** (`ctrl-shift-m` elsewhere) maximizes the pane holding
  focus — the results panel when the grid or the message log has it, the
  editor otherwise — and restores the layout when something is already
  maximized.
- **View ▸ Maximize Editor** and **View ▸ Maximize Results** (also in the
  `:` palette) pick the pane outright; the maximized one is check-marked,
  and choosing it again restores.
- The **⤢** button at the end of the tab bar maximizes the editor, and the
  one at the end of every bottom view's footer (table, log, plan, model,
  debugger) maximizes the results panel. Either is drawn selected while its
  pane fills the window, and clicking it again restores.

The status bar stays. Maximizing never changes which panels are switched on
(cmd-1/2/3), so restoring brings back the side panels and the split as they
were. Pressing one of those toggles while a pane is maximized restores
first: a panel the maximize was hiding simply comes back, while cmd-3 on a
maximized results panel restores and then hides it.

Maximizing the results panel shows it even when cmd-3 had hidden it, and
focus moves into it, so the keyboard keeps working with the editor out of
sight — cmd-enter still runs the statement at the editor's cursor. Clicking
a [plan](query-plan.md) frame selects its SQL in the editor, so that click
restores the layout first.

Results that arrive while the editor is maximized do not pop the panel
open; the status bar reports the run as usual. Starting a
[debug session](debugging.md) does restore a maximized editor, since the
debug panel takes the results panel's place; with the results panel
maximized it stays, and the debug panel fills the window.

The maximized pane is saved in `config.json` (`"maximized": "editor"` or
`"results"`) and comes back on the next launch.
