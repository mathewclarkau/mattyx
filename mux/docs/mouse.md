# Mouse

## Click Targets

The sidebar shows a `workspaces` header, two rows per workspace, and `+ new workspace`. Click either row of a workspace to select it. Click `+ new workspace` to create one. Drag the sidebar's right border to set a session-local width override. Configured `sidebar.max_width` limits the drag width when it is greater than zero, and the TUI still leaves at least 40 columns for panes.

Each pane has a border box. Click inside a pane to focus it. The top border is the tab bar: click a tab chip to select it, click `+` to create a PTY tab, click `‹` or `›` to scroll overflowing tabs, or wheel over the bar to scroll tab chips while keeping the active tab visible.

The status bar lists screens for the active workspace. Click a screen segment to select it. Click the trailing `+` to create a screen.

## Drag Reorder

Drag a tab chip to reorder it within the same pane. Drag it to another pane's tab bar to move the tab across panes. The dragged tab is dimmed, and the target insertion point is shown with a `▌` marker.

Drag a workspace entry in the sidebar to reorder workspaces. The drop position is shown with a horizontal `─` marker.

## Scrollbars

The scrollbar is visible only when a PTY surface can scroll. With the default `scrollbar.position = "column"`, it uses a dedicated column just inside the right border. With `"border"`, it overlays the right border.

The thumb is `▕` normally and `▐` while hovered or dragged. Clicking the thumb starts a drag without moving the viewport. Clicking the track outside the thumb jumps to that relative position, then starts a drag from the clicked anchor.

Wheel over a PTY pane focuses that pane first. On the normal screen it scrolls by three rows. On the alternate screen, if the inner app is not tracking mouse input, the TUI sends three up or down arrow keys.

## Resize

Drag pane borders to resize the matching split. Dragging a corner adjusts both intersecting split axes. The ratio is clamped from 0.05 to 0.95. Outer edges that do not correspond to a split do not change layout.

Drag the sidebar border to resize the sidebar for the current TUI session. The configured base width still comes from `sidebar.width`.

## Context Menus

Right-click a pane for `Copy` (when a selection is active), `Paste`, rename tab, new tab, new browser tab, split right, split down, close tab, and close pane. Right-click a workspace row for rename or close. Right-click a screen in the status bar for rename or close.

Menus draw bordered overlays. Up and Down move the selected row, Enter activates it, and Esc closes the menu. A right press, drag to a row, and release activates that row. A plain right-click opens the menu and leaves it open.

## Selection and Clipboard

Drag inside a PTY pane to select text. Releasing copies non-empty selected text into `mtyx`'s internal paste buffer, emits an ST-terminated OSC 52 sequence (with `tmux`/`screen` DCS passthrough when nested), and falls back to system clipboard tools (`pbcopy` on macOS, `wl-copy`/`xclip` on Linux) when the terminal lacks OSC 52 support (such as Apple's default `Terminal.app`). When no local clipboard tool succeeds over SSH, the copy toast reports `(OSC 52; C-b ] to paste, C-b m for host select)`. `Ctrl-Shift-C` and `Cmd-C` copy that selection when the host terminal delivers them. `Ctrl-Shift-V`, `Cmd-V`, middle-click, `Ctrl-b ]`, and right-click → `Paste` paste the system clipboard (or the internal paste buffer on headless SSH).

Apple Terminal.app ignores OSC 52 and keeps `Cmd-C`, `Cmd-V`, and `Ctrl-Shift-C` / `Ctrl-Shift-V` for itself (`Ctrl-Shift` beeps and never reaches `mtyx`). Locally on macOS, a drag-select writes via `pbcopy` and `Cmd-V` pastes it. Over SSH from Apple Terminal.app, hold `Option` while dragging or press `Ctrl-b m` to toggle mouse capture off (`MOUSE OFF (C-b m)` in the status bar) so you can make a native Terminal.app selection and copy with `Cmd-C`, or run `mtyx` locally on macOS (e.g. `mtyx --machine <host>` or SSH inside a local `mtyx` pane) so child OSC 52 writes are forwarded to `pbcopy`. Inside the remote session, use `Ctrl-b ]`, middle-click, or right-click → `Paste` to paste `mtyx`'s internal buffer without needing X11/Wayland. The selection stores absolute scrollback rows, so it remains stable while the viewport scrolls.

Holding a selection drag at the top or bottom content edge auto-scrolls and extends the selection. Typing clears the selection. If the selected surface exits, the selection is cleared.

Browser panes receive left press, drag, and release as CDP mouse events instead of starting text selection.

## Pointer Shape

The TUI emits OSC 22 `pointer` over clickable UI and OSC 22 `default` elsewhere. Terminals without pointer-shape support ignore it.

## Rename and URL Dialogs

Rename and browser URL prompts are centered bordered dialogs using the same `TextInput` editor. Buttons are labeled with shortcuts: `[ Clear ^C ]`, `[ Cancel esc ]`, and `[ OK ⏎ ]`.

Enter commits. Esc cancels. Ctrl-C clears. Home and Ctrl-A move to the start. End and Ctrl-E move to the end. Alt-Left and Alt-B move one word left. Alt-Right and Alt-F move one word right. Backspace deletes left, Delete and Ctrl-D delete right, Ctrl-W and Alt-Backspace delete a word left, Alt-D deletes a word right, Ctrl-K deletes to the end, and Ctrl-U deletes to the start.

Click OK to commit, Clear to clear, Cancel or outside the dialog to close, and the input row to move the cursor. Right-clicking while a prompt is open shakes the dialog instead of opening a menu.

## Terminal Mouse Mode Recovery (SSH / Remote Disconnections)

On normal exit or panic, `mtyx` restores the host terminal and explicitly extinguishes all DEC/xterm mouse-reporting private modes (`?1000l`, `?1002l`, `?1003l` any-event tracking, `?1015l`, and `?1006l` SGR coordinates) as well as resetting the OSC 22 pointer shape.

If an SSH connection to a remote host drops abruptly (`Operation timed out` / `Broken pipe`), the remote process cannot deliver its teardown sequence over the dead transport, and OpenSSH does not reset terminal-emulator private modes on disconnect. Reconnecting in the same terminal window can then feed SGR motion sequences (`35;col;rowM`) directly into a remote shell (`bash`/readline) that does not consume mouse input.

- **Immediate recovery:** press `Ctrl-C` and run `printf '\e[?1000l\e[?1002l\e[?1003l\e[?1006l'` (or `reset`), or use Ghostty's **Terminal → Reset** action.
- **Remote shell guard (`~/.bashrc`):** extinguish mouse reporting whenever the prompt renders:
  ```bash
  PS1="\[\e[?1000l\e[?1002l\e[?1003l\e[?1006l\]$PS1"
  ```
- **Local SSH wrapper (`~/.config/fish/config.fish`):** reset mouse modes locally whenever `ssh` exits:
  ```fish
  function ssh
      command ssh $argv
      printf '\e[?1000l\e[?1002l\e[?1003l\e[?1006l'
  end
  ```
