use anyhow::Result;
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;

use super::input::Editor;
use super::store::{self, Chat, ChatSummary, Store};
use crate::agent::{run_turn, system_prompt, AgentEvent};
use crate::kiwix::KiwixClient;
use crate::llm::{ChatMessage, LlmClient, Role};

/// Longest auto-generated chat title, in characters.
const TITLE_MAX: usize = 60;

/// A message as displayed in the chat pane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayMessage {
    pub kind: DisplayKind,
    pub text: String,
    /// For `Thinking` and `Subagent` blocks: whether this block was collapsed
    /// once finished. The global `show_thinking` toggle can override this for display.
    #[serde(default)]
    pub collapsed: bool,
    /// For `Subagent` blocks: the research question, shown in the collapsed header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// UI feedback (help, command results) that is not saved with the chat.
    #[serde(skip)]
    pub ephemeral: bool,
}

impl DisplayMessage {
    pub fn new(kind: DisplayKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            collapsed: false,
            title: None,
            ephemeral: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayKind {
    User,
    Assistant,
    Thinking,
    Tool,
    Error,
    Info,
    /// A `research` sub-agent's answer, shown as a collapsible block.
    Subagent,
}

/// State of the chat-list popup (Ctrl+O).
#[derive(Debug, Default)]
pub struct Picker {
    pub items: Vec<ChatSummary>,
    /// Index into `visible()`.
    pub selected: usize,
    pub filter: String,
    /// True while typing into the filter.
    pub filtering: bool,
    /// True while asking to confirm deletion of the selected chat.
    pub confirm_delete: bool,
}

impl Picker {
    /// Chats matching the filter (case-insensitive title substring).
    pub fn visible(&self) -> Vec<&ChatSummary> {
        let f = self.filter.to_lowercase();
        self.items
            .iter()
            .filter(|c| f.is_empty() || c.title.to_lowercase().contains(&f))
            .collect()
    }

    pub fn selected_item(&self) -> Option<&ChatSummary> {
        self.visible().get(self.selected).copied()
    }

    fn clamp(&mut self) {
        let n = self.visible().len();
        self.selected = self.selected.min(n.saturating_sub(1));
    }
}

/// Identity of the chat currently shown.
#[derive(Debug, Clone)]
pub struct ChatMeta {
    pub id: String,
    /// Empty until the first message is sent (or `/rename`).
    pub title: String,
    pub created: u64,
}

impl ChatMeta {
    fn fresh() -> Self {
        Self {
            id: store::new_id(),
            title: String::new(),
            created: store::now(),
        }
    }
}

/// Everything needed to run the chat session.
pub struct App {
    pub messages: Vec<DisplayMessage>,
    pub editor: Editor,
    /// Text columns per input row, recorded at draw time for vertical cursor motion.
    pub input_cols: usize,
    /// Vertical scroll offset (in wrapped lines from the top).
    pub scroll: u16,
    /// When true, the view auto-scrolls to the newest content.
    pub follow: bool,
    /// True while an agent turn is in progress (sending is disabled).
    pub busy: bool,
    pub should_quit: bool,
    /// Index of the assistant message currently receiving streamed tokens.
    current_assistant: Option<usize>,
    /// Index of the thinking block currently receiving streamed reasoning.
    current_reasoning: Option<usize>,
    /// When true, all thinking blocks are shown expanded (toggled with Tab).
    pub show_thinking: bool,
    /// Total tokens (prompt + completion) reported by the backend for the latest
    /// request, i.e. the current conversation context length. `None` until the
    /// first response arrives (or the backend doesn't report usage).
    pub context_tokens: Option<u32>,
    /// Signals the running agent task to stop (Esc). `None` when idle.
    cancel: Option<watch::Sender<bool>>,

    pub chat: ChatMeta,
    pub picker: Option<Picker>,
    store: Option<Store>,
    /// Previously sent prompts, oldest first, for Up/Down recall.
    history: Vec<String>,
    /// Position in `history` while browsing it; `None` when editing a fresh draft.
    history_idx: Option<usize>,
    /// The unsent input saved when history browsing started.
    draft: String,

    // Session context
    pub lang: String,
    pub max_rounds: usize,
    pub llm: LlmClient,
    pub kiwix: KiwixClient,
    pub kiwix_reachable: bool,
    /// Full LLM conversation history. A running turn works on a copy and hands
    /// the updated conversation back when it ends.
    conversation: Vec<ChatMessage>,

    agent_tx: UnboundedSender<AgentEvent>,
    agent_rx: Option<UnboundedReceiver<AgentEvent>>,
    /// Receives the updated conversation when a turn ends (`None` if the agent
    /// task crashed).
    turn_tx: UnboundedSender<Option<Vec<ChatMessage>>>,
    turn_rx: Option<UnboundedReceiver<Option<Vec<ChatMessage>>>>,
}

impl App {
    pub fn new(
        llm: LlmClient,
        kiwix: KiwixClient,
        kiwix_reachable: bool,
        lang: String,
        max_rounds: usize,
        store: Option<Store>,
        resume: bool,
    ) -> Self {
        let conversation = vec![ChatMessage::system(system_prompt(kiwix.base()))];
        let (agent_tx, agent_rx) = unbounded_channel();
        let (turn_tx, turn_rx) = unbounded_channel();
        let mut app = Self {
            messages: Vec::new(),
            editor: Editor::default(),
            input_cols: 1,
            scroll: 0,
            follow: true,
            busy: false,
            should_quit: false,
            current_assistant: None,
            current_reasoning: None,
            show_thinking: false,
            context_tokens: None,
            cancel: None,
            chat: ChatMeta::fresh(),
            picker: None,
            store,
            history: Vec::new(),
            history_idx: None,
            draft: String::new(),
            lang,
            max_rounds,
            llm,
            kiwix,
            kiwix_reachable,
            conversation,
            agent_tx,
            agent_rx: Some(agent_rx),
            turn_tx,
            turn_rx: Some(turn_rx),
        };
        app.info(format!(
            "Connected to LLM '{}' at {}. Kiwix: {} ({}). Type a question and press Enter; \
             Shift+Enter, Alt+Enter or Ctrl+J inserts a line break. Up/Down recalls earlier \
             prompts. Ctrl+O lists saved chats, Ctrl+N starts a new one. Tab toggles thinking. \
             Esc interrupts a running answer. Hold Shift and drag to select/copy text. \
             Type /help for all commands.",
            app.llm.model(),
            app.llm.base(),
            app.kiwix.base(),
            if app.kiwix_reachable {
                "reachable"
            } else {
                "UNREACHABLE"
            },
        ));
        match &app.store {
            Some(s) => {
                if resume {
                    match s.list() {
                        Ok(list) => match list.first() {
                            Some(latest) => {
                                let id = latest.id.clone();
                                app.load_chat(&id);
                            }
                            None => app.info("No saved chats to resume; starting a new chat."),
                        },
                        Err(e) => app.error(format!("Could not list saved chats: {e:#}")),
                    }
                }
            }
            None => app.error(
                "No data directory found; chats will not be saved. Pass --data-dir to enable saving.",
            ),
        }
        app
    }

    fn push(&mut self, kind: DisplayKind, text: impl Into<String>) {
        self.messages.push(DisplayMessage::new(kind, text));
        self.follow = true;
    }

    /// Show a status message that is not saved with the chat.
    fn info(&mut self, text: impl Into<String>) {
        self.push(DisplayKind::Info, text);
        if let Some(m) = self.messages.last_mut() {
            m.ephemeral = true;
        }
    }

    /// Show an error message that is not saved with the chat.
    fn error(&mut self, text: impl Into<String>) {
        self.push(DisplayKind::Error, text);
        if let Some(m) = self.messages.last_mut() {
            m.ephemeral = true;
        }
    }

    /// Collapse the thinking block currently streaming (if any) and stop tracking it.
    fn finalize_reasoning(&mut self) {
        if let Some(idx) = self.current_reasoning.take() {
            self.messages[idx].collapsed = true;
        }
    }

    /// Handle an event coming from the running agent task.
    fn on_agent_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::Token(t) => {
                self.finalize_reasoning();
                match self.current_assistant {
                    Some(idx) => self.messages[idx].text.push_str(&t),
                    None => {
                        self.messages
                            .push(DisplayMessage::new(DisplayKind::Assistant, t));
                        self.current_assistant = Some(self.messages.len() - 1);
                    }
                }
            }
            AgentEvent::Reasoning(r) => {
                self.current_assistant = None;
                match self.current_reasoning {
                    Some(idx) => self.messages[idx].text.push_str(&r),
                    None => {
                        self.messages
                            .push(DisplayMessage::new(DisplayKind::Thinking, r));
                        self.current_reasoning = Some(self.messages.len() - 1);
                    }
                }
            }
            AgentEvent::ToolFinished { summary } => {
                self.finalize_reasoning();
                self.current_assistant = None;
                self.push(DisplayKind::Tool, summary);
            }
            AgentEvent::SubagentAnswer { question, answer } => {
                self.finalize_reasoning();
                self.current_assistant = None;
                // Collapsed by default so the transcript stays clean; Tab expands it.
                let mut msg = DisplayMessage::new(DisplayKind::Subagent, answer);
                msg.collapsed = true;
                msg.title = Some(question);
                self.messages.push(msg);
                self.follow = true;
            }
            AgentEvent::Usage {
                prompt_tokens,
                completion_tokens,
            } => {
                // Status-bar update only; must not disturb the scroll position.
                self.context_tokens = Some(prompt_tokens + completion_tokens);
                return;
            }
            // `busy` is cleared when the conversation comes back (`on_turn_end`).
            AgentEvent::Done => {
                self.finalize_reasoning();
                self.current_assistant = None;
            }
            AgentEvent::Interrupted => {
                self.finalize_reasoning();
                self.current_assistant = None;
                self.push(DisplayKind::Info, "Generation interrupted.");
            }
            AgentEvent::Error(e) => {
                self.finalize_reasoning();
                self.current_assistant = None;
                self.push(DisplayKind::Error, e);
            }
        }
        self.follow = true;
    }

    /// The agent task finished and returned the updated conversation.
    fn on_turn_end(&mut self, conversation: Option<Vec<ChatMessage>>) {
        self.finalize_reasoning();
        self.current_assistant = None;
        self.busy = false;
        self.cancel = None;
        match conversation {
            Some(c) => self.conversation = c,
            None => self.push(DisplayKind::Error, "The agent task crashed."),
        }
        self.save();
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if self.picker.is_some() {
            self.on_picker_key(key);
            return;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let cols = self.input_cols;

        match key.code {
            // Ctrl+C clears pending input, or quits when there is none.
            KeyCode::Char('c') if ctrl => {
                if self.editor.is_empty() {
                    self.should_quit = true;
                } else {
                    self.editor.clear();
                    self.history_idx = None;
                }
            }
            KeyCode::Char('d') if ctrl => {
                if self.editor.is_empty() {
                    self.should_quit = true;
                } else {
                    self.editor.delete();
                }
            }
            KeyCode::Char('o') if ctrl => self.open_picker(),
            KeyCode::Char('n') if ctrl => self.new_chat(),
            KeyCode::Esc => {
                // Signal the running agent task to stop; it emits Interrupted.
                if let Some(c) = &self.cancel {
                    let _ = c.send(true);
                }
            }
            KeyCode::Tab => {
                // Expand/collapse all reasoning blocks.
                self.show_thinking = !self.show_thinking;
                self.follow = false;
            }
            KeyCode::PageUp => {
                self.follow = false;
                self.scroll = self.scroll.saturating_sub(5);
            }
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(5),

            KeyCode::Enter if shift || alt => self.editor.newline(),
            KeyCode::Char('j') if ctrl => self.editor.newline(),
            KeyCode::Enter => self.submit(),

            KeyCode::Up => {
                if !self.editor.move_up(cols) {
                    self.history_prev();
                }
            }
            KeyCode::Down => {
                if !self.editor.move_down(cols) {
                    self.history_next();
                }
            }
            KeyCode::Left if ctrl || alt => self.editor.word_left(),
            KeyCode::Right if ctrl || alt => self.editor.word_right(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            // With an empty input, Home/End jump through the transcript instead.
            KeyCode::Home if self.editor.is_empty() => {
                self.follow = false;
                self.scroll = 0;
            }
            KeyCode::End if self.editor.is_empty() => self.follow = true,
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Char('a') if ctrl => self.editor.home(),
            KeyCode::Char('e') if ctrl => self.editor.end(),
            KeyCode::Char('b') if alt => self.editor.word_left(),
            KeyCode::Char('f') if alt => self.editor.word_right(),
            KeyCode::Backspace if ctrl || alt => self.editor.delete_word_back(),
            KeyCode::Char('w') if ctrl => self.editor.delete_word_back(),
            KeyCode::Char('h') if ctrl => self.editor.backspace(),
            KeyCode::Delete if ctrl || alt => self.editor.delete_word_forward(),
            KeyCode::Char('d') if alt => self.editor.delete_word_forward(),
            KeyCode::Char('u') if ctrl => self.editor.kill_to_line_start(),
            KeyCode::Char('k') if ctrl => self.editor.kill_to_line_end(),
            KeyCode::Char('z') if ctrl => self.editor.undo(),
            KeyCode::Char('y') if ctrl => self.editor.redo(),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            // Plain characters; Ctrl+Alt also covers AltGr on some platforms.
            KeyCode::Char(c) if !ctrl || alt => self.editor.insert_char(c),
            _ => {}
        }
    }

    fn on_paste(&mut self, text: &str) {
        match &mut self.picker {
            Some(p) if p.filtering => {
                p.filter.push_str(&text.replace(['\r', '\n'], " "));
                p.selected = 0;
            }
            Some(_) => {}
            None => self.editor.insert_str(text),
        }
    }

    /// Recall the previous prompt from history (Up on the first input row).
    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let idx = match self.history_idx {
            None => {
                self.draft = self.editor.text();
                self.history.len() - 1
            }
            Some(0) => return,
            Some(i) => i - 1,
        };
        self.history_idx = Some(idx);
        let text = self.history[idx].clone();
        self.editor.set_text(&text);
    }

    /// Step forward through history, ending at the saved draft (Down on the last row).
    fn history_next(&mut self) {
        let Some(i) = self.history_idx else { return };
        if i + 1 < self.history.len() {
            self.history_idx = Some(i + 1);
            let text = self.history[i + 1].clone();
            self.editor.set_text(&text);
        } else {
            self.history_idx = None;
            let draft = std::mem::take(&mut self.draft);
            self.editor.set_text(&draft);
        }
    }

    /// Handle a mouse event (wheel scrolling of the transcript).
    fn on_mouse(&mut self, mouse: MouseEvent) {
        if self.picker.is_some() {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.follow = false;
                self.scroll = self.scroll.saturating_sub(3);
            }
            MouseEventKind::ScrollDown => {
                self.scroll = self.scroll.saturating_add(3);
            }
            _ => {}
        }
    }

    fn submit(&mut self) {
        let text = self.editor.text().trim().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(cmd) = text.strip_prefix('/').filter(|_| !text.contains('\n')) {
            self.editor.clear();
            self.handle_command(cmd);
            return;
        }
        if self.busy {
            // Keep the text so it can be sent once the answer finishes.
            return;
        }
        self.editor.clear();
        self.history_idx = None;
        self.draft.clear();
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        if self.chat.title.is_empty() {
            self.chat.title = title_from(&text);
        }

        self.push(DisplayKind::User, text.clone());
        self.busy = true;
        self.current_assistant = None;

        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.cancel = Some(cancel_tx);

        let llm = self.llm.clone();
        let kiwix = self.kiwix.clone();
        let lang = self.lang.clone();
        let max_rounds = self.max_rounds;
        let mut conversation = self.conversation.clone();
        let tx = self.agent_tx.clone();
        let turn_tx = self.turn_tx.clone();

        let handle = tokio::spawn(async move {
            conversation.push(ChatMessage::user(text));
            run_turn(
                &llm,
                &kiwix,
                &lang,
                max_rounds,
                &mut conversation,
                &tx,
                cancel_rx,
            )
            .await;
            conversation
        });
        // Report the result even if the agent task panics, so the UI never stays busy.
        tokio::spawn(async move {
            let _ = turn_tx.send(handle.await.ok());
        });
    }

    fn handle_command(&mut self, cmd: &str) {
        let (name, rest) = cmd
            .split_once(char::is_whitespace)
            .map(|(n, r)| (n, r.trim()))
            .unwrap_or((cmd, ""));
        match name {
            "quit" | "q" | "exit" => self.should_quit = true,
            "new" | "clear" => self.new_chat(),
            "chats" | "open" => self.open_picker(),
            "rename" => {
                if rest.is_empty() {
                    self.info(format!(
                        "Current title: '{}'. Usage: /rename <title>",
                        self.display_title()
                    ));
                } else {
                    self.chat.title = rest.to_string();
                    self.save();
                    self.info(format!("Chat renamed to '{rest}'."));
                }
            }
            "lang" => {
                if rest.is_empty() {
                    self.info(format!("Current search language: '{}'.", self.lang));
                } else {
                    self.lang = rest.to_string();
                    self.save();
                    self.info(format!("Search language set to '{rest}'."));
                }
            }
            "help" | "?" => {
                let saved = match &self.store {
                    Some(s) => format!(" Chats are saved in {}.", s.dir().display()),
                    None => " Chats are not being saved.".to_string(),
                };
                self.info(format!("{HELP}{saved}"));
            }
            other => self.error(format!(
                "Unknown command '/{other}'. Try /help for a list of commands."
            )),
        }
    }

    pub fn display_title(&self) -> &str {
        if self.chat.title.is_empty() {
            "New chat"
        } else {
            &self.chat.title
        }
    }

    /// Persist the current chat. Chats without any user message are not saved.
    fn save(&mut self) {
        let Some(store) = &self.store else { return };
        let turns = self
            .messages
            .iter()
            .filter(|m| m.kind == DisplayKind::User)
            .count();
        if turns == 0 {
            return;
        }
        let conversation = match self.conversation.first() {
            Some(m) if m.role == Role::System => self.conversation[1..].to_vec(),
            _ => self.conversation.clone(),
        };
        let chat = Chat {
            id: self.chat.id.clone(),
            title: self.display_title().to_string(),
            created: self.chat.created,
            updated: store::now(),
            model: self.llm.model().to_string(),
            lang: self.lang.clone(),
            turns,
            messages: self
                .messages
                .iter()
                .filter(|m| !m.ephemeral)
                .cloned()
                .collect(),
            conversation,
        };
        if let Err(e) = store.save(&chat) {
            self.error(format!("Could not save chat: {e:#}"));
        }
    }

    /// Reset the view and conversation to an empty chat (without saving).
    fn reset(&mut self) {
        self.messages.clear();
        self.conversation.truncate(1); // keep the system prompt
        self.current_assistant = None;
        self.current_reasoning = None;
        self.context_tokens = None;
        self.chat = ChatMeta::fresh();
        self.follow = true;
        self.scroll = 0;
    }

    /// Whether switching chats is allowed; explains why not otherwise.
    fn can_switch(&mut self) -> bool {
        if self.busy {
            self.info(
                "Wait for the answer to finish (or press Esc to interrupt) before switching chats.",
            );
            return false;
        }
        true
    }

    fn new_chat(&mut self) {
        if !self.can_switch() {
            return;
        }
        self.save();
        self.reset();
        self.info("New chat started. Ctrl+O opens saved chats.");
    }

    fn load_chat(&mut self, id: &str) {
        if !self.can_switch() {
            return;
        }
        let Some(store) = &self.store else { return };
        let chat = match store.load(id) {
            Ok(c) => c,
            Err(e) => {
                self.error(format!("Could not open chat: {e:#}"));
                return;
            }
        };
        self.save();
        self.reset();
        self.chat = ChatMeta {
            id: chat.id,
            title: chat.title,
            created: chat.created,
        };
        self.messages = chat.messages;
        self.conversation.extend(chat.conversation);
        if !chat.lang.is_empty() {
            self.lang = chat.lang;
        }
        for m in self.messages.iter().filter(|m| m.kind == DisplayKind::User) {
            if self.history.last() != Some(&m.text) {
                self.history.push(m.text.clone());
            }
        }
        let note = if !chat.model.is_empty() && chat.model != self.llm.model() {
            format!(" It was started with model '{}'.", chat.model)
        } else {
            String::new()
        };
        self.info(format!("Opened chat '{}'.{note}", self.display_title()));
    }

    fn open_picker(&mut self) {
        if !self.can_switch() {
            return;
        }
        let Some(store) = &self.store else {
            self.error("Chats are not being saved (no data directory).");
            return;
        };
        match store.list() {
            Ok(items) => {
                // Pre-select the open chat when it has been saved.
                let selected = items.iter().position(|c| c.id == self.chat.id).unwrap_or(0);
                self.picker = Some(Picker {
                    items,
                    selected,
                    ..Picker::default()
                });
            }
            Err(e) => self.error(format!("Could not list saved chats: {e:#}")),
        }
    }

    fn on_picker_key(&mut self, key: KeyEvent) {
        let Some(p) = self.picker.as_mut() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if p.confirm_delete {
            p.confirm_delete = false;
            if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                if let Some(id) = p.selected_item().map(|c| c.id.clone()) {
                    self.delete_chat(&id);
                }
            }
            return;
        }

        let len = p.visible().len();
        match key.code {
            KeyCode::Char('c') | KeyCode::Char('o') if ctrl => self.picker = None,
            KeyCode::Esc if p.filtering => {
                p.filtering = false;
                p.filter.clear();
                p.clamp();
            }
            KeyCode::Esc => self.picker = None,
            KeyCode::Up => p.selected = p.selected.saturating_sub(1),
            KeyCode::Down => p.selected = (p.selected + 1).min(len.saturating_sub(1)),
            KeyCode::PageUp => p.selected = p.selected.saturating_sub(10),
            KeyCode::PageDown => p.selected = (p.selected + 10).min(len.saturating_sub(1)),
            KeyCode::Enter => {
                if let Some(id) = p.selected_item().map(|c| c.id.clone()) {
                    self.picker = None;
                    if id != self.chat.id {
                        self.load_chat(&id);
                    }
                }
            }
            KeyCode::Backspace if p.filtering => {
                p.filter.pop();
                p.selected = 0;
            }
            KeyCode::Char(c) if p.filtering && !ctrl => {
                p.filter.push(c);
                p.selected = 0;
            }
            KeyCode::Char('q') => self.picker = None,
            KeyCode::Char('k') => p.selected = p.selected.saturating_sub(1),
            KeyCode::Char('j') => p.selected = (p.selected + 1).min(len.saturating_sub(1)),
            KeyCode::Home | KeyCode::Char('g') => p.selected = 0,
            KeyCode::End | KeyCode::Char('G') => p.selected = len.saturating_sub(1),
            KeyCode::Char('/') => p.filtering = true,
            KeyCode::Char('d') | KeyCode::Delete if len > 0 => p.confirm_delete = true,
            KeyCode::Char('n') => {
                self.picker = None;
                self.new_chat();
            }
            _ => {}
        }
    }

    fn delete_chat(&mut self, id: &str) {
        let Some(store) = &self.store else { return };
        if let Err(e) = store.delete(id) {
            self.error(format!("Could not delete chat: {e:#}"));
            return;
        }
        if let Some(p) = self.picker.as_mut() {
            p.items.retain(|c| c.id != id);
            p.clamp();
        }
        if id == self.chat.id {
            self.reset();
            self.info("The open chat was deleted; started a new chat.");
        }
    }
}

const HELP: &str = "\
Keys: Enter send · Shift+Enter / Alt+Enter / Ctrl+J line break · Up/Down move or recall \
earlier prompts · Ctrl+←/→ word · Home/End line (with empty input: top/bottom of transcript) · \
Ctrl+W delete word · Ctrl+U/Ctrl+K delete to line start/end · Ctrl+Z/Ctrl+Y undo/redo · \
Ctrl+O saved chats · Ctrl+N new chat · Tab thinking · PgUp/PgDn scroll · Esc interrupt · \
Ctrl+C clear input/quit. \
Commands: /new (or /clear), /chats, /rename <title>, /lang <code>, /help, /quit. \
In the chat list: Enter open · / filter · d delete · n new · Esc close.";

/// A chat title derived from the first prompt: its first line, shortened.
fn title_from(text: &str) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= TITLE_MAX {
        first.to_string()
    } else {
        let mut t: String = first.chars().take(TITLE_MAX - 1).collect();
        t = t.trim_end().to_string();
        t.push('…');
        t
    }
}

/// Set up the terminal, run the event loop, and restore the terminal on exit.
pub async fn run(mut app: App) -> Result<()> {
    let (mut terminal, enhanced) = init_terminal()?;
    let result = event_loop(&mut terminal, &mut app).await;
    app.save();
    restore_terminal(&mut terminal, enhanced)?;
    result
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    let mut input_events = EventStream::new();
    let mut rx = app.agent_rx.take().expect("event loop started twice");
    let mut turn_rx = app.turn_rx.take().expect("event loop started twice");

    terminal.draw(|f| ui::draw(f, app))?;

    loop {
        tokio::select! {
            // Terminal input.
            maybe_event = input_events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) => app.on_key(key),
                    Some(Ok(Event::Mouse(mouse))) => app.on_mouse(mouse),
                    Some(Ok(Event::Paste(text))) => app.on_paste(&text),
                    Some(Ok(Event::Resize(_, _))) => {}
                    Some(Err(e)) => return Err(e.into()),
                    None => app.should_quit = true,
                    _ => {}
                }
            }
            // Agent updates. Drain as many as are ready to batch redraws.
            Some(ev) = rx.recv() => {
                app.on_agent_event(ev);
                while let Ok(ev) = rx.try_recv() {
                    app.on_agent_event(ev);
                }
            }
            Some(conversation) = turn_rx.recv() => {
                // Apply the turn's final events before saving it.
                while let Ok(ev) = rx.try_recv() {
                    app.on_agent_event(ev);
                }
                app.on_turn_end(conversation);
            }
        }

        if app.should_quit {
            break;
        }
        terminal.draw(|f| ui::draw(f, app))?;
    }
    Ok(())
}

/// Returns the terminal and whether keyboard enhancement flags were pushed.
fn init_terminal() -> Result<(Terminal<CrosstermBackend<std::io::Stdout>>, bool)> {
    use std::io::Write;

    use crossterm::event::{
        EnableBracketedPaste, KeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    };
    use crossterm::terminal::{
        enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    };
    let mut stdout = std::io::stdout();
    enable_raw_mode()?;
    crossterm::execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    // Terminals speaking the kitty keyboard protocol report Shift+Enter distinctly
    // from Enter; elsewhere Alt+Enter / Ctrl+J insert a line break instead.
    let enhanced = supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        crossterm::execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    // Enable only basic button/wheel reporting (mode 1000) plus SGR extended
    // coordinates (mode 1006). We deliberately avoid crossterm's EnableMouseCapture,
    // which also turns on drag/motion tracking (modes 1002/1003) and thereby breaks
    // the terminal's native click-drag text selection. Wheel events are still
    // reported as button presses under mode 1000, so scrolling keeps working, while
    // Shift+drag reliably selects text for copying.
    write!(stdout, "\x1b[?1000h\x1b[?1006h")?;
    stdout.flush()?;
    let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    Ok((terminal, enhanced))
}

fn restore_terminal(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    enhanced: bool,
) -> Result<()> {
    use std::io::Write;

    use crossterm::event::{DisableBracketedPaste, PopKeyboardEnhancementFlags};
    use crossterm::terminal::{disable_raw_mode, LeaveAlternateScreen};
    if enhanced {
        crossterm::execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags)?;
    }
    disable_raw_mode()?;
    // Disable the mouse reporting modes enabled in `init_terminal`.
    write!(terminal.backend_mut(), "\x1b[?1006l\x1b[?1000l")?;
    crossterm::execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;
    Ok(())
}

use crate::tui::ui;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_use_first_line_and_are_shortened() {
        assert_eq!(title_from("Who was Ada?\nMore detail"), "Who was Ada?");
        let long = "word ".repeat(30);
        let t = title_from(&long);
        assert!(t.chars().count() <= TITLE_MAX);
        assert!(t.ends_with('…'));
    }
}
