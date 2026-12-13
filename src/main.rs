mod api;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Days, NaiveDateTime, Utc};
use chrono_tz::Tz;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use lmspec::{
    classroom::v1::{Assignment, ProgressStatus, StudentAssignment},
    common::v1::{ResourceMetadata, ResourceRef, TextFormat, content_block::Block as ContentBlock},
    tasks::v1::PersonalTask,
};
use prost_types::Timestamp;
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Cell, Padding, Paragraph, Row, Table, TableState, Wrap},
};

use api::{Api, Snapshot};

const DATE_INPUT: &str = "%Y-%m-%d %H:%M";

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Assignments,
    Tasks,
}

enum Screen {
    List,
    Assignment(Box<Assignment>),
    Form(Box<TaskForm>),
    Delete(ResourceRef, String),
}

struct TaskForm {
    task: PersonalTask,
    title: String,
    deadline: String,
    original_deadline: String,
    edit_title: bool,
    edit_deadline: bool,
    focus_deadline: bool,
}

impl TaskForm {
    fn new(task: PersonalTask, data: &Snapshot) -> Self {
        let creating = task.metadata.is_none();
        let method = if creating {
            "CreatePersonalTask"
        } else {
            "UpdatePersonalTask"
        };
        let edit_title = data.capabilities.task_field(method, "title");
        let edit_deadline = data.capabilities.task_field(method, "due_at");
        let original_deadline =
            local_time(task.due_at.as_ref(), data.zone, DATE_INPUT).unwrap_or_default();
        let deadline = if creating && edit_deadline {
            Utc::now()
                .with_timezone(&data.zone)
                .date_naive()
                .checked_add_days(Days::new(1))
                .and_then(|day| day.and_hms_opt(17, 0, 0))
                .map(|date| date.format(DATE_INPUT).to_string())
                .unwrap_or_default()
        } else {
            original_deadline.clone()
        };
        Self {
            title: task.title.clone(),
            task,
            deadline,
            original_deadline,
            edit_title,
            edit_deadline,
            focus_deadline: !edit_title && edit_deadline,
        }
    }

    fn input(&mut self) -> Option<&mut String> {
        if self.focus_deadline && self.edit_deadline {
            Some(&mut self.deadline)
        } else if self.edit_title {
            Some(&mut self.title)
        } else {
            None
        }
    }

    fn request(&self, zone: Tz) -> Result<Option<(PersonalTask, Vec<String>)>> {
        let mut task = self.task.clone();
        let creating = task.metadata.is_none();
        let mut fields = Vec::new();
        if self.edit_title && (creating || self.title.trim() != task.title) {
            if self.title.trim().is_empty() {
                bail!("Enter a task title");
            }
            task.title = self.title.trim().to_owned();
            fields.push("title".into());
        }
        if self.edit_deadline && (creating || self.deadline != self.original_deadline) {
            task.due_at = if self.deadline.trim().is_empty() {
                None
            } else {
                let parsed = NaiveDateTime::parse_from_str(self.deadline.trim(), DATE_INPUT)
                    .context("Enter a deadline as YYYY-MM-DD HH:MM")?;
                let at = parsed
                    .and_local_timezone(zone)
                    .single()
                    .context("Choose an unambiguous deadline in the displayed time zone")?;
                Some(Timestamp {
                    seconds: at.timestamp(),
                    nanos: 0,
                })
            };
            fields.push("due_at".into());
        }
        Ok((creating || !fields.is_empty()).then_some((task, fields)))
    }
}

struct App {
    data: Snapshot,
    tab: Tab,
    screen: Screen,
    assignments: TableState,
    tasks: TableState,
    notice: String,
    detail_offset: u16,
}

fn reference(metadata: Option<&ResourceMetadata>) -> Option<&ResourceRef> {
    metadata?.r#ref.as_ref()
}

fn clean(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn local_time(value: Option<&Timestamp>, zone: Tz, format: &str) -> Option<String> {
    let value = value?;
    let time = DateTime::from_timestamp(value.seconds, u32::try_from(value.nanos).ok()?)?;
    Some(time.with_timezone(&zone).format(format).to_string())
}

fn deadline(value: Option<&Timestamp>, zone: Tz) -> String {
    local_time(value, zone, "%b %d %H:%M").unwrap_or_else(|| "—".into())
}

fn progress_label(progress: ProgressStatus) -> &'static str {
    match progress {
        ProgressStatus::NotStarted => "Not started",
        ProgressStatus::InProgress => "In progress",
        ProgressStatus::Completed => "Completed",
        ProgressStatus::Unspecified => "—",
    }
}

fn due_key(due: Option<&Timestamp>) -> (bool, i64, i32) {
    due.map_or((true, 0, 0), |due| (false, due.seconds, due.nanos))
}

impl App {
    fn new(data: Snapshot) -> Self {
        let mut app = Self {
            data,
            tab: Tab::Assignments,
            screen: Screen::List,
            assignments: TableState::default(),
            tasks: TableState::default(),
            notice: String::new(),
            detail_offset: 0,
        };
        app.sort();
        app
    }

    fn sort(&mut self) {
        let deadlines: std::collections::HashMap<_, _> = self
            .data
            .progress
            .iter()
            .filter_map(|row| {
                Some((
                    &row.assignment.as_ref()?.resource_id,
                    row.effective_due_at.as_ref()?,
                ))
            })
            .collect();
        let key = |item: &Assignment| {
            let effective = reference(item.metadata.as_ref())
                .and_then(|id| deadlines.get(&id.resource_id).copied());
            due_key(effective.or(item.due_at.as_ref()))
        };
        self.data
            .assignments
            .sort_by(|a, b| key(a).cmp(&key(b)).then(a.title.cmp(&b.title)));
        self.data.tasks.sort_by(|a, b| {
            due_key(a.due_at.as_ref())
                .cmp(&due_key(b.due_at.as_ref()))
                .then(a.title.cmp(&b.title))
        });
        clamp(&mut self.assignments, self.data.assignments.len());
        clamp(&mut self.tasks, self.data.tasks.len());
    }

    fn assignment(&self) -> Option<&Assignment> {
        self.data.assignments.get(self.assignments.selected()?)
    }
    fn task(&self) -> Option<&PersonalTask> {
        self.data.tasks.get(self.tasks.selected()?)
    }

    fn status(&self, assignment: &Assignment) -> Option<&StudentAssignment> {
        let reference = reference(assignment.metadata.as_ref())?;
        self.data
            .progress
            .iter()
            .find(|row| row.assignment.as_ref() == Some(reference))
    }

    fn section(&self, assignment: &Assignment) -> &str {
        let Some(section) = assignment.section.as_ref() else {
            return "—";
        };
        self.data
            .sections
            .iter()
            .find(|item| reference(item.metadata.as_ref()) == Some(section))
            .map_or("—", |item| item.title.as_str())
    }

    async fn refresh(&mut self, api: &Api, message: &str) {
        match api.snapshot().await {
            Ok(data) => {
                self.data = data;
                if !self.data.capabilities.tasks() {
                    self.tab = Tab::Assignments;
                }
                self.sort();
                self.notice = message.into();
            }
            Err(error) => self.notice = format!("{message}. Refresh failed: {error:#}"),
        }
    }

    async fn key(&mut self, key: KeyCode, api: &Api) -> bool {
        match &mut self.screen {
            Screen::Form(form) => match key {
                KeyCode::Esc => self.screen = Screen::List,
                KeyCode::Tab | KeyCode::BackTab if form.edit_title && form.edit_deadline => {
                    form.focus_deadline = !form.focus_deadline;
                }
                KeyCode::Char(c) if !c.is_control() => {
                    if let Some(input) = form.input() {
                        input.push(c);
                    }
                }
                KeyCode::Backspace => {
                    if let Some(input) = form.input() {
                        input.pop();
                    }
                }
                KeyCode::Enter => match form.request(self.data.zone) {
                    Ok(None) => self.screen = Screen::List,
                    Ok(Some((task, mask))) => match api.save_task(task, mask).await {
                        Ok(()) => {
                            self.screen = Screen::List;
                            self.refresh(api, "Task saved").await;
                        }
                        Err(error) => self.notice = format!("Save failed: {error:#}"),
                    },
                    Err(error) => self.notice = format!("{error:#}"),
                },
                _ => {}
            },
            Screen::Delete(reference, _) => match key {
                KeyCode::Char('y') => {
                    let result = api.delete_task(reference.clone()).await;
                    self.screen = Screen::List;
                    match result {
                        Ok(()) => self.refresh(api, "Task deleted").await,
                        Err(error) => self.notice = format!("Delete failed: {error:#}"),
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') => self.screen = Screen::List,
                _ => {}
            },
            Screen::Assignment(assignment) => match key {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.detail_offset = self.detail_offset.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.detail_offset = self.detail_offset.saturating_add(1)
                }
                KeyCode::Esc | KeyCode::Enter => self.screen = Screen::List,
                KeyCode::Char('1' | '2' | '3') if self.data.capabilities.progress() => {
                    let progress = match key {
                        KeyCode::Char('1') => ProgressStatus::NotStarted,
                        KeyCode::Char('2') => ProgressStatus::InProgress,
                        _ => ProgressStatus::Completed,
                    };
                    let id = reference(assignment.metadata.as_ref());
                    let row = self
                        .data
                        .progress
                        .iter_mut()
                        .find(|row| id.is_some() && row.assignment.as_ref() == id);
                    if let Some(row) = row
                        && let Some(reference) = reference(row.metadata.as_ref()).cloned()
                    {
                        match api.update_progress(reference, progress).await {
                            Ok(changed) => {
                                *row = changed;
                                self.notice = "Progress saved".into();
                            }
                            Err(error) => {
                                self.notice = format!("Progress update failed: {error:#}")
                            }
                        }
                    }
                }
                KeyCode::Char('q') => return true,
                _ => {}
            },
            Screen::List => match key {
                KeyCode::Char('q') | KeyCode::Esc => return true,
                KeyCode::Tab if self.data.capabilities.tasks() => {
                    self.tab = if self.tab == Tab::Assignments {
                        Tab::Tasks
                    } else {
                        Tab::Assignments
                    };
                    self.notice.clear();
                }
                KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
                KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
                KeyCode::Char('r') => self.refresh(api, "Refreshed").await,
                KeyCode::Enter if self.tab == Tab::Assignments => {
                    if let Some(assignment) = self.assignment().cloned() {
                        let mut detail = assignment;
                        if self.data.capabilities.assignment_detail()
                            && let Some(id) = reference(detail.metadata.as_ref()).cloned()
                        {
                            match api.assignment(id).await {
                                Ok(loaded) => detail = loaded,
                                Err(error) => {
                                    self.notice = format!("Details unavailable: {error:#}")
                                }
                            }
                        }
                        self.detail_offset = 0;
                        self.screen = Screen::Assignment(Box::new(detail));
                    }
                }
                KeyCode::Char('n')
                    if self.tab == Tab::Tasks && self.data.capabilities.task_create() =>
                {
                    self.notice.clear();
                    self.screen =
                        Screen::Form(Box::new(TaskForm::new(PersonalTask::default(), &self.data)));
                }
                KeyCode::Char('e')
                    if self.tab == Tab::Tasks && self.data.capabilities.task_update() =>
                {
                    if let Some(task) = self
                        .task()
                        .filter(|t| reference(t.metadata.as_ref()).is_some())
                        .cloned()
                    {
                        self.notice.clear();
                        self.screen = Screen::Form(Box::new(TaskForm::new(task, &self.data)));
                    }
                }
                KeyCode::Char('d')
                    if self.tab == Tab::Tasks && self.data.capabilities.task_delete() =>
                {
                    if let Some(task) = self.task()
                        && let Some(id) = reference(task.metadata.as_ref()).cloned()
                    {
                        self.screen = Screen::Delete(id, task.title.clone());
                    }
                }
                _ => {}
            },
        }
        false
    }

    fn move_selection(&mut self, offset: isize) {
        let (state, len) = if self.tab == Tab::Assignments {
            (&mut self.assignments, self.data.assignments.len())
        } else {
            (&mut self.tasks, self.data.tasks.len())
        };
        if len > 0 {
            state.select(Some(
                state
                    .selected()
                    .unwrap_or(0)
                    .saturating_add_signed(offset)
                    .min(len - 1),
            ));
        }
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        let [header, body, footer, status] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let mut top = vec![Span::styled(
            " KESTREL ",
            Style::new()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )];
        top.push(if self.tab == Tab::Assignments {
            Span::raw("  Assignments").bold()
        } else {
            Span::raw("  Assignments").dim()
        });
        if self.data.capabilities.tasks() {
            top.push(if self.tab == Tab::Tasks {
                Span::raw("  Personal tasks").bold()
            } else {
                Span::raw("  Personal tasks").dim()
            });
        }
        top.push(Span::raw(format!("  ·  {}", self.data.zone)).dim());
        frame.render_widget(Paragraph::new(Line::from(top)), header);

        let panel = |title| {
            Block::bordered()
                .title(title)
                .padding(Padding::horizontal(1))
        };
        let keys = match &self.screen {
            Screen::List if self.tab == Tab::Assignments => {
                let rows =
                    self.data
                        .assignments
                        .iter()
                        .map(|item| {
                            Row::new([
                                clean(&item.title),
                                clean(self.section(item)),
                                deadline(
                                    self.status(item)
                                        .and_then(|state| state.effective_due_at.as_ref())
                                        .or(item.due_at.as_ref()),
                                    self.data.zone,
                                ),
                                progress_label(self.status(item).map_or(
                                    ProgressStatus::Unspecified,
                                    StudentAssignment::progress,
                                ))
                                .into(),
                            ])
                        })
                        .collect::<Vec<_>>();
                if rows.is_empty() {
                    frame.render_widget(
                        Paragraph::new("No assignments available.").block(panel(" Assignments ")),
                        body,
                    );
                } else {
                    frame.render_stateful_widget(
                        table(
                            rows,
                            ["Assignment", "Class", "Deadline", "Progress"],
                            [
                                Constraint::Fill(3),
                                Constraint::Fill(2),
                                Constraint::Length(15),
                                Constraint::Length(12),
                            ],
                        )
                        .block(panel(" Assignments ")),
                        body,
                        &mut self.assignments,
                    );
                }
                format!(
                    " ↑/↓ Move   Enter Details{}   r Refresh   q Quit",
                    if self.data.capabilities.tasks() {
                        "   Tab Tasks"
                    } else {
                        ""
                    }
                )
            }
            Screen::List => {
                let rows = self
                    .data
                    .tasks
                    .iter()
                    .map(|item| {
                        Row::new([
                            clean(&item.title),
                            deadline(item.due_at.as_ref(), self.data.zone),
                            progress_label(item.progress()).into(),
                        ])
                    })
                    .collect::<Vec<_>>();
                if rows.is_empty() {
                    frame.render_widget(
                        Paragraph::new("No personal tasks.").block(panel(" Personal tasks ")),
                        body,
                    );
                } else {
                    frame.render_stateful_widget(
                        table(
                            rows,
                            ["Task", "Deadline", "Progress"],
                            [
                                Constraint::Fill(1),
                                Constraint::Length(18),
                                Constraint::Length(12),
                            ],
                        )
                        .block(panel(" Personal tasks ")),
                        body,
                        &mut self.tasks,
                    );
                }
                let mut keys = String::from(" ↑/↓ Move   Tab Assignments");
                if self.data.capabilities.task_create() {
                    keys.push_str("   n New");
                }
                if self.task().is_some() && self.data.capabilities.task_update() {
                    keys.push_str("   e Edit");
                }
                if self.task().is_some() && self.data.capabilities.task_delete() {
                    keys.push_str("   d Delete");
                }
                keys.push_str("   r Refresh   q Quit");
                keys
            }
            Screen::Assignment(item) => {
                let state = self.status(item);
                let can_update = self.data.capabilities.progress()
                    && state.and_then(|s| reference(s.metadata.as_ref())).is_some();
                let progress =
                    state.map_or(ProgressStatus::Unspecified, StudentAssignment::progress);
                let due = state
                    .and_then(|s| s.effective_due_at.as_ref())
                    .or(item.due_at.as_ref());
                let mut lines = vec![
                    Line::from(clean(&item.title)).bold(),
                    Line::from(format!(
                        "{}   ·   Due {}   ·   {}",
                        clean(self.section(item)),
                        deadline(due, self.data.zone),
                        progress_label(progress)
                    )),
                    Line::default(),
                ];
                if let Some(instructions) = &item.instructions {
                    for block in &instructions.blocks {
                        match &block.block {
                            Some(ContentBlock::Text(text)) => {
                                let body = if text.format() == TextFormat::Html {
                                    html2text::from_read(
                                        text.body.as_bytes(),
                                        usize::from(body.width.saturating_sub(4).max(12)),
                                    )
                                    .unwrap_or_else(|_| text.body.clone())
                                } else {
                                    text.body.clone()
                                };
                                lines.extend(body.lines().map(|line| Line::from(clean(line))));
                            }
                            Some(ContentBlock::File(file)) => lines
                                .push(Line::from(format!("Attachment: {}", clean(&file.filename)))),
                            Some(ContentBlock::Link(link)) => lines.push(Line::from(clean(
                                link.title.as_deref().unwrap_or(&link.url),
                            ))),
                            None => {}
                        }
                    }
                } else {
                    lines.push(Line::from("Instructions unavailable.").dim());
                }
                let limit = lines
                    .len()
                    .saturating_sub(usize::from(body.height.saturating_sub(2)));
                self.detail_offset = self
                    .detail_offset
                    .min(u16::try_from(limit).unwrap_or(u16::MAX));
                frame.render_widget(
                    Paragraph::new(lines)
                        .block(panel(" Assignment details "))
                        .wrap(Wrap { trim: true })
                        .scroll((self.detail_offset, 0)),
                    body,
                );
                if can_update {
                    " Esc Back   ↑/↓ Scroll   1 Not started   2 In progress   3 Completed".into()
                } else {
                    " Esc Back   ↑/↓ Scroll".into()
                }
            }
            Screen::Form(form) => {
                let mut lines = Vec::new();
                if form.edit_title {
                    lines.push(Line::from("Title").bold());
                    lines.push(input_line(&form.title, !form.focus_deadline));
                }
                if form.edit_deadline {
                    lines.push(Line::default());
                    lines.push(
                        Line::from(format!("Deadline · YYYY-MM-DD HH:MM ({})", self.data.zone))
                            .bold(),
                    );
                    lines.push(input_line(&form.deadline, form.focus_deadline));
                }
                let title = if form.task.metadata.is_some() {
                    " Edit task "
                } else {
                    " New task "
                };
                frame.render_widget(
                    Paragraph::new(lines)
                        .block(panel(title))
                        .wrap(Wrap { trim: false }),
                    body,
                );
                " Tab Change field   Enter Save   Esc Cancel".into()
            }
            Screen::Delete(_, title) => {
                frame.render_widget(
                    Paragraph::new(format!("Delete “{}”?", clean(title)))
                        .block(panel(" Delete personal task "))
                        .wrap(Wrap { trim: true }),
                    body,
                );
                " y Delete   n Cancel   Esc Back".into()
            }
        };
        frame.render_widget(Paragraph::new(keys).fg(Color::Cyan), footer);
        frame.render_widget(Paragraph::new(clean(&self.notice)).dim(), status);
    }
}

fn input_line(value: &str, focused: bool) -> Line<'static> {
    let display = format!("{}{}", clean(value), if focused { "▏" } else { "" });
    if focused {
        Line::from(display).fg(Color::Cyan)
    } else {
        Line::from(display)
    }
}

fn table<const N: usize>(
    rows: Vec<Row<'static>>,
    headers: [&'static str; N],
    widths: [Constraint; N],
) -> Table<'static> {
    Table::new(rows, widths)
        .header(Row::new(
            headers.map(|name| Cell::new(name).bold().fg(Color::Cyan)),
        ))
        .row_highlight_style(
            Style::new()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("› ")
}

fn clamp(state: &mut TableState, len: usize) {
    state.select(if len == 0 {
        None
    } else {
        Some(state.selected().unwrap_or(0).min(len - 1))
    });
}

async fn run(terminal: &mut DefaultTerminal, app: &mut App, api: &Api) -> Result<()> {
    loop {
        terminal.draw(|frame| app.draw(frame))?;
        if let Event::Key(key) = event::read()?
            && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        {
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return Ok(());
            }
            if key.kind == KeyEventKind::Repeat
                && !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Backspace)
            {
                continue;
            }
            if app.key(key.code, api).await {
                return Ok(());
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let endpoint =
        std::env::var("KESTREL_ENDPOINT").unwrap_or_else(|_| "http://127.0.0.1:50051".into());
    let token = std::env::var("CORVUS_GRPC_TOKEN").ok();
    let api = Api::connect(&endpoint, token.as_deref()).await?;
    let data = api.snapshot().await.context("Could not load Kestrel")?;
    let mut app = App::new(data);
    let mut terminal = ratatui::try_init()?;
    let result = run(&mut terminal, &mut app, &api).await;
    let restore = ratatui::try_restore();
    result?;
    restore?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_form_converts_local_deadlines_and_rejects_dst_fold() {
        let mut form = TaskForm {
            task: PersonalTask::default(),
            title: "Read".into(),
            deadline: "2026-11-02 09:00".into(),
            original_deadline: String::new(),
            edit_title: true,
            edit_deadline: true,
            focus_deadline: false,
        };
        let zone = chrono_tz::America::New_York;
        let (task, mask) = form.request(zone).unwrap().unwrap();
        assert_eq!(mask, ["title", "due_at"]);
        let expected = "2026-11-02T14:00:00Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(task.due_at.unwrap().seconds, expected.timestamp());
        form.deadline = "2026-11-01 01:30".into();
        assert!(form.request(zone).is_err());
    }

    #[test]
    fn provider_text_cannot_emit_terminal_controls() {
        assert_eq!(clean("Class\u{1b}[31m\nTitle\u{0007}"), "Class [31m Title ");
    }
}
