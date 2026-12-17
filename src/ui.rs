use crate::SPINNER;
use crate::tree::{Tree, remove_path};
use human_bytes::human_bytes;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use std::io;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Width, in cells, of the little size bar drawn in front of each entry.
const BAR_WIDTH: usize = 16;

/// How long the loop waits for input per frame while a deletion is running —
/// also the spinner's frame duration.
const DELETE_TICK: Duration = Duration::from_millis(80);

/// A deletion running on a worker thread.
///
/// `remove_dir_all` on a large directory can take minutes, and running it
/// inline froze the UI mid-popup with no sign anything was happening. The
/// filesystem work now happens off the UI thread and reports back over `rx`
/// while the main loop keeps repainting a spinner.
struct Deletion {
    /// Node being removed; detached from the tree once the worker reports OK.
    idx: usize,
    name: String,
    /// Bytes the entry accounted for, shown in the popup so a long wait on a
    /// huge directory reads as expected rather than as a hang.
    size: u64,
    /// Row the cursor sat on, restored (clamped) once the list shrinks.
    row: usize,
    rx: mpsc::Receiver<io::Result<()>>,
    started: Instant,
}

impl Deletion {
    /// Spinner frame for the elapsed time, so the animation is driven by the
    /// clock rather than by however often the loop happens to wake.
    fn frame(&self) -> char {
        let step = (self.started.elapsed().as_millis() / DELETE_TICK.as_millis()) as usize;
        SPINNER[step % SPINNER.len()]
    }
}

/// Interactive navigator over an already-built [`Tree`]. Holds only a cursor
/// into the arena (`current` directory + the selected row); the tree itself is
/// immutable, so navigation is just swapping indices and re-sorting children.
pub struct App<'a> {
    tree: &'a mut Tree,
    /// Index of the directory currently being listed.
    current: usize,
    /// `current`'s children, largest first — cached so we sort once per move.
    children: Vec<usize>,
    state: ListState,
    /// Number of visible rows in the list body, cached each `draw` so that
    /// PageUp/PageDown can jump by a full screenful. Starts at 1 until the
    /// first frame measures the real viewport.
    page: u16,
    /// When true, a "really quit?" popup is up and captures all input — so an
    /// accidental `q`/`Esc` can't drop you out of the app without a second,
    /// deliberate confirmation.
    confirm_quit: bool,
    /// When true, a "delete this?" popup is up and captures all input. Set from
    /// `Ctrl+D`; only an explicit yes actually removes anything from disk.
    confirm_delete: bool,
    /// Set while a deletion is in flight on a worker thread; captures all input
    /// and makes the loop wake on a timer to animate the spinner.
    deleting: Option<Deletion>,
    /// Last delete error, shown in the footer until the next action clears it.
    error: Option<String>,
    quit: bool,
}

impl<'a> App<'a> {
    pub fn new(tree: &'a mut Tree) -> Self {
        let root = tree.root_idx;
        let mut app = App {
            tree,
            current: root,
            children: Vec::new(),
            state: ListState::default(),
            page: 1,
            confirm_quit: false,
            confirm_delete: false,
            deleting: None,
            error: None,
            quit: false,
        };
        app.rebuild(None);
        app
    }

    /// Refresh the cached child list for `current` and place the cursor. When
    /// `select` names a child index, select that row (used when stepping *up*,
    /// so the folder you came from stays highlighted); otherwise select the
    /// first row.
    fn rebuild(&mut self, select: Option<usize>) {
        self.children = self.tree.children_by_size(self.current);
        let pos = select
            .and_then(|child| self.children.iter().position(|&c| c == child))
            .unwrap_or(0);
        self.state
            .select((!self.children.is_empty()).then_some(pos));
    }

    fn selected_child(&self) -> Option<usize> {
        self.state.selected().map(|row| self.children[row])
    }

    /// Descend into the highlighted row if it's a directory.
    fn enter(&mut self) {
        if let Some(child) = self.selected_child()
            && self.tree.nodes[child].is_dir()
        {
            self.current = child;
            self.rebuild(None);
        }
    }

    /// Flip apparent ↔ allocated. Totals change, so re-sort the current list —
    /// but keep the same entry highlighted rather than snapping back to the top.
    fn toggle_size_mode(&mut self) {
        let keep = self.selected_child();
        self.tree.toggle_mode();
        self.rebuild(keep);
    }

    /// Step up to the parent directory, re-selecting the folder we left.
    fn go_up(&mut self) {
        if let Some(parent) = self.tree.nodes[self.current].parent {
            let came_from = self.current;
            self.current = parent;
            self.rebuild(Some(came_from));
        }
    }

    /// Hand the highlighted entry to a worker thread for removal. Returns at
    /// once; the main loop then animates a spinner until the worker reports,
    /// and [`App::poll_delete`] applies the outcome.
    fn start_delete(&mut self) {
        let Some(child) = self.selected_child() else {
            return;
        };
        // Resolve the path up front, on the UI thread: it's derived from the
        // tree, which the worker can't borrow.
        let path = self.tree.path_of(child);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(remove_path(&path));
        });

        self.error = None;
        self.deleting = Some(Deletion {
            idx: child,
            name: self.tree.nodes[child].name.to_string_lossy().into_owned(),
            size: self.tree.nodes[child].total_size,
            row: self.state.selected().unwrap_or(0),
            rx,
            started: Instant::now(),
        });
    }

    /// Wait out one spinner frame of an in-flight deletion, then apply the
    /// result if the worker has finished. Input is swallowed meanwhile: the
    /// entry is mid-removal, so acting on the tree would be meaningless.
    ///
    /// Only the bookkeeping half of the delete happens here — the disk work is
    /// already done by the time the worker reports.
    fn poll_delete(&mut self) -> io::Result<()> {
        if event::poll(DELETE_TICK)? {
            let _ = event::read()?;
        }

        let Some(del) = &self.deleting else {
            return Ok(());
        };
        let result = match del.rx.try_recv() {
            Ok(result) => result,
            // Still working — keep the spinner up for another frame.
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            // The worker dropped its sender without reporting, which only
            // happens if it panicked. Don't wait on it forever.
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("delete worker stopped unexpectedly"))
            }
        };

        let del = self.deleting.take().expect("checked just above");
        match result {
            Ok(()) => {
                self.tree.detach(del.idx);
                self.children = self.tree.children_by_size(self.current);
                self.state.select(match self.children.len() {
                    0 => None,
                    len => Some(del.row.min(len - 1)),
                });
            }
            Err(e) => self.error = Some(format!("Delete failed: {e}")),
        }
        Ok(())
    }

    pub fn run(mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        while !self.quit {
            terminal.draw(|frame| self.draw(frame))?;
            // A deletion in flight means waking on a timer to keep the spinner
            // moving; otherwise there's nothing to animate, so block on input.
            if self.deleting.is_some() {
                self.poll_delete()?;
            } else if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                self.on_key(key.code, key.modifiers);
            }
        }
        Ok(())
    }

    fn on_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        // While the quit popup is up it owns the keyboard: only an explicit
        // yes commits, and any other key backs out. That way the same `q`/`Esc`
        // that opened it can't also confirm it by accident.
        if self.confirm_quit {
            match code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => self.quit = true,
                _ => self.confirm_quit = false,
            }
            return;
        }

        // Same deal for the delete popup: only a deliberate yes removes the
        // highlighted entry from disk; anything else cancels.
        if self.confirm_delete {
            self.confirm_delete = false;
            if let KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter = code {
                self.start_delete();
            }
            return;
        }

        // Ctrl+D arms the delete confirmation, but only when a row is selected.
        if let KeyCode::Char('d') = code
            && mods.contains(KeyModifiers::CONTROL)
        {
            if self.selected_child().is_some() {
                self.confirm_delete = true;
            }
            return;
        }

        match code {
            KeyCode::Char('q') | KeyCode::Esc => self.confirm_quit = true,
            KeyCode::Down | KeyCode::Char('j') => self.state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => self.state.select_previous(),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.enter(),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => self.go_up(),
            KeyCode::PageDown => self.state.scroll_down_by(self.page),
            KeyCode::PageUp => self.state.scroll_up_by(self.page),
            KeyCode::Home => self.state.select_first(),
            KeyCode::End => self.state.select_last(),
            KeyCode::Char('a') => self.toggle_size_mode(),
            _ => {}
        }
    }

    fn draw(&mut self, frame: &mut ratatui::Frame) {
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        // Remember how many rows the list can show (body height minus its top
        // and bottom borders) so PageUp/PageDown jump by a full screenful.
        self.page = body.height.saturating_sub(2).max(1);

        // Header: the path being viewed and its aggregate size.
        let node = &self.tree.nodes[self.current];
        let title = Line::from(vec![
            Span::styled(
                self.tree
                    .path_of(self.current)
                    .to_string_lossy()
                    .into_owned(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                human_bytes(node.total_size as f64),
                Style::default().fg(Color::Cyan),
            ),
            Span::raw("  "),
            Span::styled(
                format!("({})", self.tree.mode().label()),
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(title).block(Block::default().borders(Borders::ALL).title(" fsz ")),
            header,
        );

        // Body: one row per child, size-sorted, with a proportional bar.
        let max = self
            .children
            .first()
            .map(|&c| self.tree.nodes[c].total_size)
            .unwrap_or(0);
        let items: Vec<ListItem> = self
            .children
            .iter()
            .map(|&child| self.row(child, max))
            .collect();

        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL))
            .highlight_style(
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        frame.render_stateful_widget(list, body, &mut self.state);

        // Footer: the last delete error if there is one, otherwise key hints.
        let footer_widget = if let Some(err) = &self.error {
            Paragraph::new(format!(" {err} ")).style(Style::default().fg(Color::Red))
        } else {
            let hint = if self.children.is_empty() {
                " (empty)   ↑/↓ move · → enter · ← back · a size · q quit "
            } else {
                " ↑/↓ move · PgUp/PgDn page · →/⏎ enter · ←/⌫ back · a size · ^D delete · q quit "
            };
            Paragraph::new(hint).style(Style::default().fg(Color::DarkGray))
        };
        frame.render_widget(footer_widget, footer);

        // Confirmations, drawn last so they sit on top of everything.
        if self.confirm_quit {
            self.draw_quit_popup(frame);
        }
        if self.confirm_delete {
            self.draw_delete_popup(frame);
        }
        if let Some(del) = &self.deleting {
            self.draw_delete_progress(frame, del);
        }
    }

    /// Progress dialog for an in-flight deletion: a spinner, what's going
    /// away, how big it was and how long it's been running — enough that a
    /// multi-minute `remove_dir_all` reads as work rather than as a freeze.
    fn draw_delete_progress(&self, frame: &mut ratatui::Frame, del: &Deletion) {
        let area = centered_rect(frame.area(), 48, 6);
        frame.render_widget(Clear, area);

        let body = Paragraph::new(vec![
            Line::from(vec![
                Span::styled(del.frame().to_string(), Style::default().fg(Color::Yellow)),
                Span::raw(" Deleting…"),
            ])
            .centered(),
            Line::from(Span::styled(
                del.name.as_str(),
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .centered(),
            Line::from(Span::styled(
                format!(
                    "{} · {}s",
                    human_bytes(del.size as f64),
                    del.started.elapsed().as_secs()
                ),
                Style::default().fg(Color::DarkGray),
            ))
            .centered(),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Deleting ")
                .border_style(Style::default().fg(Color::Yellow)),
        );
        frame.render_widget(body, area);
    }

    /// A centered "delete?" dialog naming the highlighted entry.
    fn draw_delete_popup(&self, frame: &mut ratatui::Frame) {
        let name = self
            .selected_child()
            .map(|c| self.tree.nodes[c].name.to_string_lossy().into_owned())
            .unwrap_or_default();

        let area = centered_rect(frame.area(), 44, 6);
        frame.render_widget(Clear, area);

        let body = Paragraph::new(vec![
            Line::from("Delete permanently?").centered(),
            Line::from(Span::styled(
                name,
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .centered(),
            Line::from(vec![
                Span::styled(
                    "Y",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("es    "),
                Span::styled(
                    "N",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::raw("o"),
            ])
            .centered(),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Confirm delete ")
                .border_style(Style::default().fg(Color::Red)),
        );
        frame.render_widget(body, area);
    }

    /// A small centered "really quit?" dialog over the current view.
    fn draw_quit_popup(&self, frame: &mut ratatui::Frame) {
        let area = centered_rect(frame.area(), 34, 5);
        // Clear wipes the cells behind the popup so the list doesn't show
        // through its interior.
        frame.render_widget(Clear, area);

        let body = Paragraph::new(vec![
            Line::from("Quit fsz?").centered(),
            Line::from(vec![
                Span::styled(
                    "Y",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("es    "),
                Span::styled(
                    "N",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::raw("o"),
            ])
            .centered(),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Confirm ")
                .border_style(Style::default().fg(Color::Yellow)),
        );
        frame.render_widget(body, area);
    }

    /// Render a single child as `[bar]  size  name`, dirs shown with a trailing
    /// slash and tinted so they read as navigable.
    fn row(&self, child: usize, max: u64) -> ListItem<'static> {
        let node = &self.tree.nodes[child];
        let frac = if max == 0 {
            0.0
        } else {
            node.total_size as f64 / max as f64
        };
        let filled = (frac * BAR_WIDTH as f64).round() as usize;
        let bar: String = "█".repeat(filled) + &"░".repeat(BAR_WIDTH - filled);

        let mut name = node.name.to_string_lossy().into_owned();
        let name_style = if node.is_dir() {
            name.push('/');
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };

        ListItem::new(Line::from(vec![
            Span::styled(bar, Style::default().fg(Color::Green)),
            Span::raw("  "),
            Span::styled(
                format!("{:>10}", human_bytes(node.total_size as f64)),
                Style::default().fg(Color::Cyan),
            ),
            Span::raw("  "),
            Span::styled(name, name_style),
        ]))
    }
}

/// Carve a `width` × `height` rectangle centered inside `area`, for popups.
fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let [row] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(area);
    let [cell] = Layout::horizontal([Constraint::Length(width)])
        .flex(Flex::Center)
        .areas(row);
    cell
}
