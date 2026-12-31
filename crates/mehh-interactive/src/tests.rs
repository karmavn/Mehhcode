use super::*;
use mehh_coding_agent::session::SessionManager;
use mehh_coding_agent::settings::Settings;
use mehh_ai::{Model, ModelCost};

mod commands;
mod events;
mod mehhcat;
mod ui_waves;
mod render;
mod state;

fn make_test_session_in(cwd: std::path::PathBuf) -> AgentSession {
    std::fs::create_dir_all(&cwd).unwrap();
    let session_mgr = SessionManager::in_memory(&cwd);
    let faux = mehh_ai::FauxProvider::new();
    let model = Model {
        id: "test-model".to_string(),
        name: "Test Model".to_string(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        base_url: "http://localhost".to_string(),
        reasoning: true,
        input: vec!["text".to_string()],
        cost: ModelCost::default(),
        context_window: 100_000,
        max_tokens: 4096,
        headers: None,
        ..Default::default()
    };
    AgentSession::new(cwd, model, Arc::new(faux), session_mgr, Settings::default())
}
fn make_test_session() -> AgentSession {
    let temp_dir = std::env::temp_dir().join(format!("mehh_test_int_{}", uuid::Uuid::now_v7()));
    make_test_session_in(temp_dir)
}
fn make_test_state() -> InteractiveState {
    InteractiveState::new(Vec::new(), &Settings::default())
}
fn temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
/// A minimal terminal emulator: enough to check where a rendered frame lands.
struct Screen {
    rows: usize,
    cols: usize,
    cells: Vec<Vec<char>>,
    row: usize,
    col: usize,
}
impl Screen {
    fn new(rows: usize, cols: usize) -> Self {
        Self {
            rows,
            cols,
            cells: vec![vec![' '; cols]; rows],
            row: 0,
            col: 0,
        }
    }

    fn feed(&mut self, data: &str) {
        let chars: Vec<char> = data.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '\x1b' if chars.get(i + 1) == Some(&'[') => {
                    let mut j = i + 2;
                    let mut params = String::new();
                    while j < chars.len() && !chars[j].is_ascii_alphabetic() {
                        params.push(chars[j]);
                        j += 1;
                    }
                    let final_byte = chars.get(j).copied().unwrap_or('m');
                    self.apply_csi(&params, final_byte);
                    i = j + 1;
                }
                '\x1b' => {
                    let mut j = i + 2;
                    while j < chars.len() && chars[j] != '\u{7}' && chars[j] != '\x1b' {
                        j += 1;
                    }
                    i = j + 1;
                }
                '\r' => {
                    self.col = 0;
                    i += 1;
                }
                '\n' => {
                    self.row = (self.row + 1).min(self.rows - 1);
                    i += 1;
                }
                c => {
                    if self.row < self.rows && self.col < self.cols {
                        self.cells[self.row][self.col] = c;
                    }
                    self.col += 1;
                    i += 1;
                }
            }
        }
    }

    fn apply_csi(&mut self, params: &str, final_byte: char) {
        let numbers: Vec<usize> = params.split(';').filter_map(|p| p.parse().ok()).collect();
        let first: usize = numbers.first().copied().unwrap_or(1);
        match final_byte {
            'A' => self.row = self.row.saturating_sub(first),
            'B' => self.row = (self.row + first).min(self.rows - 1),
            'C' => self.col = (self.col + first).min(self.cols - 1),
            'D' => self.col = self.col.saturating_sub(first),
            'H' | 'f' => {
                let row = numbers.first().copied().unwrap_or(1);
                let col = numbers.get(1).copied().unwrap_or(1);
                self.row = row.saturating_sub(1).min(self.rows - 1);
                self.col = col.saturating_sub(1).min(self.cols - 1);
            }
            'K' => {
                let row = self.row;
                if first == 2 {
                    for c in 0..self.cols {
                        self.cells[row][c] = ' ';
                    }
                } else {
                    for c in self.col..self.cols {
                        self.cells[row][c] = ' ';
                    }
                }
            }
            _ => {}
        }
    }

    fn line(&self, row: usize) -> String {
        self.cells[row]
            .iter()
            .collect::<String>()
            .trim_end()
            .to_string()
    }
}
fn mouse_event(
    kind: crossterm::event::MouseEventKind,
    row: usize,
    col: usize,
) -> crossterm::event::MouseEvent {
    crossterm::event::MouseEvent {
        kind,
        column: col as u16,
        row: row as u16,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }
}

fn find_click_pos(
    state: &InteractiveState,
    pred: impl Fn(&ClickAction) -> bool,
) -> (usize, usize) {
    let regions = state.click_regions.lock().unwrap();
    let region = regions
        .iter()
        .find(|r| pred(&r.action))
        .expect("expected matching ClickRegion in frame");
    (region.row, region.col_start)
}


