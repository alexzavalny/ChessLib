use crate::{
    engine,
    library::{self, Event, Filter, ImportStats, Loaded, Page, Request},
    pgn::{Game, Replay},
    practice,
};
use eframe::egui::{self, Color32, RichText, Vec2};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject},
    sel,
};
use objc2_app_kit::{NSApplication, NSControlStateValueOff, NSControlStateValueOn, NSMenu, NSMenuItem, NSSound};
use objc2_foundation::{NSData, NSString, NSUserDefaults, ns_string};
use shakmaty::{ByColor, ByRole, Color, EnPassantMode, Move, Piece, Position, Role, Setup, Square, fen::Fen};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
// Palette sampled from the app icon; see docs/design.md.
const CLOTH: Color32 = Color32::from_rgb(23, 62, 33);
const GREEN: Color32 = Color32::from_rgb(37, 72, 48);
const CLOTH_SHADOW: Color32 = Color32::from_rgb(5, 35, 14);
const PAPER: Color32 = Color32::from_rgb(247, 236, 221);
const IVORY: Color32 = Color32::from_rgb(245, 233, 214);
const FOLD: Color32 = Color32::from_rgb(203, 185, 155);
const BEVEL: Color32 = Color32::from_rgb(189, 165, 129);
const RIBBON: Color32 = Color32::from_rgb(205, 76, 5);
const BRILLIANT: Color32 = Color32::from_rgb(28, 176, 246);
const BLUNDER: Color32 = Color32::from_rgb(206, 17, 30);
const RIBBON_LIGHT: Color32 = Color32::from_rgb(239, 116, 33);
const LIBRARY_PAPER: Color32 = Color32::from_rgb(250, 247, 239);
const LIBRARY_RULE: Color32 = Color32::from_rgb(195, 185, 165);
const LIBRARY_DESK: Color32 = Color32::from_rgb(224, 215, 198);
const LIBRARY_CARD: Color32 = Color32::from_rgb(230, 221, 204);
const LIBRARY_FIELD: Color32 = Color32::from_rgb(247, 244, 235);
const LIBRARY_GOLD: Color32 = Color32::from_rgb(221, 151, 55);
const LIBRARY_SELECTION: Color32 = Color32::from_rgb(209, 215, 186);
const INK: Color32 = Color32::from_rgb(38, 40, 32);
const MUTED: Color32 = Color32::from_rgb(112, 100, 80);

#[derive(Clone, Copy)]
struct PlaySettings {
    human: Color,
    level: u8,
    /// Play Maia, a net that moves like a human of `rating`, instead of Stockfish at `level`.
    maia: bool,
    rating: u16,
    show_evaluation: bool,
}
/// What the "Play vs computer" dialog starts with, from its button or P.
const NEW_PLAY: PlaySettings = PlaySettings { human: Color::White, level: 5, maia: false, rating: 1500, show_evaluation: true };

impl PlaySettings {
    fn opponent(&self) -> &'static str {
        if self.maia { "Maia" } else { "Stockfish" }
    }

    fn strength(&self) -> String {
        if self.maia { format!("Rating {}", self.rating) } else { format!("Level {}", self.level) }
    }
}

/// What leaves the open game, held while the "Save changes?" dialog asks about unsaved edits.
#[derive(Clone, Copy)]
enum Leave {
    Select(i64),
    NewBoard,
    Play(PlaySettings),
    Train(Option<i64>),
    Practice(i64, bool),
    Export(bool),
    LibraryFolder,
    Close,
}

/// A game against Stockfish, kept in memory and never saved to the library.
struct Play {
    settings: PlaySettings,
    /// The computer's search and the node it is replying to.
    job: Option<(usize, engine::Job)>,
    error: Option<String>,
    /// The library game that was open, restored when the player leaves.
    stash: (Option<Loaded>, Option<Replay>, usize),
    /// Set when replaying reviewed mistakes instead of playing Stockfish.
    train: Option<Train>,
    /// Set when practising the open game's lines instead of playing Stockfish.
    practice: Option<Practice>,
}

struct Train {
    puzzles: Vec<library::Puzzle>,
    index: usize,
    revealed: bool,
}

/// Move practice: the student plays one side of the open game's move tree (the book) from memory
/// and the app plays the other. The board shows a scratch game of the moves played, which grows a
/// variation for each line, so the book itself is never edited.
struct Practice {
    student: (i64, String),
    /// The side the student plays.
    color: Color,
    book: Replay,
    notes: crate::pgn::Notes,
    /// Each book node's card when the move to it is the student's, and every line with such a move.
    cards: Vec<Option<practice::Key>>,
    lines: Vec<Vec<usize>>,
    record: HashMap<practice::Key, practice::Card>,
    /// Only the lines with a move the student missed before, the move missed most first.
    most_missed: bool,
    /// Each next line is picked at random out of those left instead of by schedule.
    random: bool,
    /// The line being practised, and the index on it the board goes back to before going on.
    line: usize,
    start: usize,
    rewinding: bool,
    /// The book node the board shows; the board's node is the same position in the scratch game.
    book_at: usize,
    /// When the next automatic step happens: a step back, the opponent's move or the next line.
    wait: Instant,
    /// The student already missed the move now asked, so it counts once.
    missed: bool,
    feedback: String,
    line_mistakes: usize,
    /// This session: lines finished, moves found, moves missed.
    score: (usize, usize, usize),
    /// Lines left this session: those with a move due when it began (every line when none was).
    /// A line leaves once played through with none of its moves due; with none left, it is done.
    todo: Vec<usize>,
    /// The macOS system sound to play next: Glass for a line without mistakes, Basso for a wrong move.
    sound: Option<&'static str>,
    /// Moves never answered before, shown with an arrow this session; played along it they don't count.
    shown: HashSet<practice::Key>,
    /// This line showed a move with an arrow, so it goes again at once, from memory.
    again: bool,
}

impl Practice {
    /// Practice for `color` on `book`; it has no lines when the book has no move for that side, and
    /// nothing to do with `most_missed` when the student has missed none of them.
    fn new(student: (i64, String), color: Color, book: Replay, notes: crate::pgn::Notes, record: HashMap<practice::Key, practice::Card>, most_missed: bool, random: bool) -> Self {
        let cards = practice::cards(&book, color);
        let lines = practice::lines(&book, &cards);
        let mut practice = Practice {
            student, color, book, notes, cards, lines, record, most_missed, random,
            line: 0, start: 0, rewinding: false, book_at: 0, wait: Instant::now(),
            missed: false, feedback: String::new(), line_mistakes: 0, score: (0, 0, 0), todo: vec![], sound: None,
            shown: HashSet::new(), again: false,
        };
        let now = practice::now();
        let (lines, cards, record) = (&practice.lines, &practice.cards, &practice.record);
        practice.todo = if most_missed {
            (0..lines.len()).filter(|&l| practice::misses(&lines[l], cards, record) > 0).collect()
        } else {
            let due: Vec<usize> = (0..lines.len()).filter(|&l| practice::due(&lines[l], cards, record, now)).collect();
            if due.is_empty() { (0..lines.len()).collect() } else { due }
        };
        if !practice.todo.is_empty() {
            practice.next_line(None);
        }
        practice
    }
    /// Picks the next line and where to go back to for it; `last` is the line just finished.
    fn next_line(&mut self, last: Option<usize>) {
        let now = practice::now();
        if !std::mem::take(&mut self.again) {
            self.line = if self.random {
                // RandomState is seeded randomly and differs on every call: enough for a shuffle.
                practice::random(&self.todo, last, std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), now))
            } else {
                practice::pick(&self.lines, &self.cards, &self.record, now, &self.todo, last, self.most_missed)
            };
        }
        self.start = practice::start(&self.book, &self.lines[self.line], self.book_at, &self.cards, &self.record, now);
        self.rewinding = true;
        self.missed = false;
        self.line_mistakes = 0;
    }
    /// The book node the line asks for next, when there is one.
    fn expected(&self) -> Option<usize> {
        (!self.rewinding).then(|| self.lines[self.line].get(self.book.nodes[self.book_at].ply + 1).copied()).flatten()
    }
    fn your_turn(&self) -> bool {
        self.expected().is_some() && self.book.nodes[self.book_at].position.as_ref().is_some_and(|p| p.turn() == self.color)
    }
    /// The student's next move, to show with an arrow, when they have never answered it.
    fn hint(&self) -> Option<Move> {
        let next = self.expected().filter(|_| self.your_turn())?;
        let key = self.cards[next].as_ref()?;
        let new = self.record.get(key).is_none_or(|c| c.reviews == 0) && !self.shown.contains(key);
        new.then(|| practice::book_move(&self.book, next)).flatten()
    }
    /// Records the student's answer for the move to book node `node` and saves it.
    fn answer(&mut self, db: &rusqlite::Connection, node: usize, right: bool) -> anyhow::Result<()> {
        if right {
            self.score.1 += 1;
        } else {
            self.score.2 += 1;
            self.line_mistakes += 1;
        }
        let Some(key) = &self.cards[node] else { return Ok(()) };
        let card = self.record.entry(key.clone()).or_default();
        card.answer(right, practice::now());
        library::save_practice(db, self.student.0, key, card)
    }
    /// Plays book node `node`, a child of the one shown, onto the scratch board at `at`.
    fn advance(&mut self, game: &mut Game, board: &mut Replay, at: &mut usize, node: usize, now: Instant) -> anyhow::Result<()> {
        let movement = practice::book_move(&self.book, node).ok_or_else(|| anyhow::anyhow!("The book move cannot be played"))?;
        *at = game.play(board, *at, movement)?;
        self.book_at = node;
        self.missed = false;
        let end = self.lines[self.line].last() == Some(&node);
        if end {
            self.score.0 += usize::from(!self.again);
            if !practice::due(&self.lines[self.line], &self.cards, &self.record, practice::now()) {
                self.todo.retain(|&l| l != self.line);
            }
            self.feedback = match self.line_mistakes {
                _ if self.again => "Line shown. Now play it again without arrows.".into(),
                _ if self.todo.is_empty() => "All lines done! Leave practice, or start it again to go over them once more.".into(),
                0 => "Line complete — no mistakes.".into(),
                1 => "Line complete — 1 mistake. It will come back soon.".into(),
                n => format!("Line complete — {n} mistakes. It will come back soon."),
            };
            if self.line_mistakes == 0 {
                self.sound = Some("Glass");
            }
        }
        self.wait = now + Duration::from_millis(if end { 1500 } else { 550 });
        Ok(())
    }
    /// Takes the next automatic step once its time has come: one move back towards the line's
    /// start, the opponent's book move, or on to the next line.
    fn step(&mut self, game: &mut Game, board: &mut Replay, at: &mut usize, now: Instant) -> anyhow::Result<()> {
        if now < self.wait || self.todo.is_empty() {
            return Ok(());
        }
        if self.rewinding {
            if self.book_at != self.lines[self.line][self.start] {
                self.book_at = self.book.nodes[self.book_at].parent.unwrap_or(0);
                *at = board.nodes[*at].parent.unwrap_or(0);
                self.wait = now + Duration::from_millis(180);
                return Ok(());
            }
            // A beat at the parting point before the line goes on.
            self.rewinding = false;
            self.feedback.clear();
            self.wait = now + Duration::from_millis(600);
            return Ok(());
        }
        match self.expected() {
            None => {
                self.next_line(Some(self.line));
                Ok(())
            }
            Some(next) if !self.your_turn() => self.advance(game, board, at, next, now),
            Some(_) => Ok(()),
        }
    }
    /// The student's move: the line's book move goes on; any other is a mistake to try again,
    /// unless it is the student's move in another line of the book.
    fn try_move(&mut self, db: &rusqlite::Connection, game: &mut Game, board: &mut Replay, at: &mut usize, movement: Move, now: Instant) -> anyhow::Result<()> {
        let Some(expected) = self.expected().filter(|_| self.your_turn()) else { return Ok(()) };
        let hinted = self.hint().is_some();
        if practice::book_move(&self.book, expected) == Some(movement) {
            let saved = if hinted {
                self.shown.extend(self.cards[expected].clone());
                self.again = true;
                Ok(())
            } else if self.missed {
                Ok(())
            } else {
                self.answer(db, expected, true)
            };
            self.feedback.clear();
            self.advance(game, board, at, expected, now)?;
            return saved;
        }
        let Some(position) = self.book.nodes[self.book_at].position.clone() else { return Ok(()) };
        let san = shakmaty::san::SanPlus::from_move(position, movement);
        self.sound = Some("Basso");
        if self.book.nodes[self.book_at].children.iter().any(|&c| practice::book_move(&self.book, c) == Some(movement)) {
            self.feedback = format!("{san} is in the book too, but this line goes another way. Try again.");
            return Ok(());
        }
        if hinted {
            self.feedback = format!("{san} isn't the book move. Follow the arrow.");
            return Ok(());
        }
        self.feedback = format!("{san} isn't the book move. Try again.");
        if self.missed {
            return Ok(());
        }
        self.missed = true;
        self.answer(db, expected, false)
    }
    /// Plays the book move for the student; it counts as a mistake.
    fn show_move(&mut self, db: &rusqlite::Connection, game: &mut Game, board: &mut Replay, at: &mut usize, now: Instant) -> anyhow::Result<()> {
        let Some(expected) = self.expected().filter(|_| self.your_turn()) else { return Ok(()) };
        let saved = if self.missed { Ok(()) } else { self.answer(db, expected, false) };
        self.feedback.clear();
        self.advance(game, board, at, expected, now)?;
        saved
    }
}

/// The "Move practice" dialog: every student, the chosen one, a new name being typed, and the
/// chosen student's standing in the open game for the colour it was worked out for.
struct PracticeSetup {
    students: Vec<(i64, String)>,
    student: Option<i64>,
    name: String,
    most_missed: bool,
    summary: Option<((i64, bool), String)>,
    /// "Erase progress" was clicked and waits for a yes.
    erase: bool,
}

/// The keys that follow the board's numbered branch arrows.
const BRANCH_KEYS: [egui::Key; 9] = [
    egui::Key::Num1, egui::Key::Num2, egui::Key::Num3, egui::Key::Num4, egui::Key::Num5,
    egui::Key::Num6, egui::Key::Num7, egui::Key::Num8, egui::Key::Num9,
];

/// The library's file name inside its folder.
pub const LIBRARY_FILE: &str = "library.sqlite3";

/// Points ⌘Q at the window's close button, which asks about unsaved edits; winit's Quit calls
/// terminate:, which quits without asking.
fn quit_by_closing() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(menu) = NSApplication::sharedApplication(mtm).mainMenu().and_then(|m| m.itemAtIndex(0)?.submenu()) else { return };
    // SAFETY: both are AppKit's own selectors, and a nil target is any menu item's default.
    let quit = unsafe { menu.indexOfItemWithTarget_andAction(None, Some(sel!(terminate:))) };
    if let Some(item) = (quit >= 0).then(|| menu.itemAtIndex(quit)).flatten() {
        unsafe { item.setAction(Some(sel!(performClose:))) };
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and MenuTarget does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = (egui::Context, Cell<Option<isize>>)]
    /// Receives the File and View menus' items and keeps the picked item's tag for the next frame.
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(pick:))]
        fn pick(&self, item: &NSMenuItem) {
            self.ivars().1.set(Some(item.tag()));
            self.ivars().0.request_repaint();
        }
    }
);

// File menu item tags.
const IMPORT: isize = 0;
const EXPORT_GAME: isize = 1;
const EXPORT_RESULTS: isize = 2;
const COPY_IMAGE: isize = 3;
/// A View menu item's tag is this plus its panel's index in `PANELS`.
const VIEW: isize = 100;

/// The panels View toggles, in menu order; ⌘1…⌘9, ⌘0 follow it. Their indexes are `App::shown`'s.
const PANELS: [&str; 10] = ["Library", "Study Desk", "Moves", "Notes", "Stockfish", "Game Review", "Game Details & PGN", "Game Header", "Evaluation Bar", "Evaluation Graph"];
const LIBRARY: usize = 0;
const DESK: usize = 1;
const MOVES: usize = 2;
const NOTES: usize = 3;
const STOCKFISH: usize = 4;
const REVIEW: usize = 5;
const DETAILS: usize = 6;
const HEADER: usize = 7;
const EVALUATION_BAR: usize = 8;
const GRAPH: usize = 9;
const THEMES: isize = 200;
const FONTS: isize = 300;

/// The interface typeface, picked in View ▸ Font.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Font {
    Inter,
    FiraSans,
    SourceSerif,
}

impl Font {
    const ALL: [Self; 3] = [Self::Inter, Self::FiraSans, Self::SourceSerif];

    fn title(self) -> &'static str {
        match self {
            Self::Inter => "Inter",
            Self::FiraSans => "Fira Sans",
            Self::SourceSerif => "Source Serif",
        }
    }

    /// Regular and semibold faces.
    fn faces(self) -> [&'static [u8]; 2] {
        match self {
            Self::Inter => [include_bytes!("../assets/Inter-Regular.ttf"), include_bytes!("../assets/Inter-SemiBold.ttf")],
            Self::FiraSans => [include_bytes!("../assets/FiraSans-Regular.ttf"), include_bytes!("../assets/FiraSans-SemiBold.ttf")],
            Self::SourceSerif => [include_bytes!("../assets/SourceSerif4-Regular.ttf"), include_bytes!("../assets/SourceSerif4-SemiBold.ttf")],
        }
    }

    /// Puts this font first in the proportional stack and its semibold in `desk_bold`'s; egui's own fonts stay as fallback.
    fn apply(self, ctx: &egui::Context) {
        let mut fonts = egui::FontDefinitions::default();
        let [regular, bold] = self.faces();
        fonts.font_data.insert("regular".into(), egui::FontData::from_static(regular).into());
        fonts.font_data.insert("bold".into(), egui::FontData::from_static(bold).into());
        let proportional = fonts.families.entry(egui::FontFamily::Proportional).or_default();
        proportional.insert(0, "regular".into());
        if let Ok(bytes) = std::fs::read("/System/Library/Fonts/Apple Symbols.ttf") {
            fonts.font_data.insert("symbols".into(), egui::FontData::from_owned(bytes).into());
            fonts.families.entry(egui::FontFamily::Proportional).or_default().push("symbols".into());
        }
        let fallback = fonts.families[&egui::FontFamily::Proportional][1..].to_vec();
        fonts.families.insert(egui::FontFamily::Name("bold".into()), [vec!["bold".into()], fallback].concat());
        ctx.set_fonts(fonts);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Theme {
    Stone,
    Folio,
    Cameo,
    Yuletide,
    Marble,
    Playroom,
}

impl Theme {
    const ALL: [Self; 6] = [Self::Stone, Self::Folio, Self::Cameo, Self::Yuletide, Self::Marble, Self::Playroom];

    fn title(self) -> &'static str {
        match self {
            Self::Stone => "Stone",
            Self::Folio => "Folio",
            Self::Cameo => "Cameo",
            Self::Yuletide => "Yuletide",
            Self::Marble => "Marble",
            Self::Playroom => "Playroom",
        }
    }

    fn from_preferences(theme: Option<&str>, pieces: Option<&str>, board: Option<&str>) -> Self {
        [theme, pieces].into_iter().flatten()
            .find_map(|title| Self::ALL.into_iter().find(|theme| theme.title() == title))
            .unwrap_or_else(|| match board {
                Some("Walnut") => Self::Folio,
                Some("Slate") => Self::Marble,
                Some("Plum") => Self::Cameo,
                _ => Self::Stone,
            })
    }

    fn load_pieces(self, ctx: &egui::Context) -> egui::TextureHandle {
        let png: &[u8] = match self {
            Self::Stone => include_bytes!("../assets/stone-pieces.png"),
            Self::Folio => include_bytes!("../assets/folio-pieces.png"),
            Self::Cameo => include_bytes!("../assets/cameo-pieces.png"),
            Self::Yuletide => include_bytes!("../assets/yuletide-pieces.png"),
            Self::Marble => include_bytes!("../assets/marble-pieces.png"),
            Self::Playroom => include_bytes!("../assets/playroom-pieces.png"),
        };
        let art = image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .expect("embedded chess piece atlas must be a valid PNG")
            .into_rgba8();
        debug_assert_eq!(art.dimensions(), (1536, 512));
        ctx.load_texture(
            self.title(),
            egui::ColorImage::from_rgba_unmultiplied([1536, 512], art.as_raw()),
            egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
        )
    }

    fn frame(self) -> Color32 {
        match self {
            Self::Stone => CLOTH,
            Self::Folio => Color32::from_rgb(79, 48, 34),
            Self::Cameo => Color32::from_rgb(65, 44, 66),
            Self::Yuletide => Color32::from_rgb(31, 72, 60),
            Self::Marble => Color32::from_rgb(37, 56, 73),
            Self::Playroom => Color32::from_rgb(43, 76, 100),
        }
    }

    fn square_tint(self, light: bool, changed: bool) -> Color32 {
        // Light and dark squares followed by their last-move highlights.
        let colors = match self {
            Self::Stone => [[255, 250, 231], [128, 157, 132], [241, 239, 169], [181, 193, 119]],
            Self::Folio => [[248, 228, 196], [181, 139, 101], [246, 232, 153], [190, 169, 99]],
            Self::Cameo => [[247, 234, 242], [173, 145, 173], [248, 225, 175], [196, 159, 113]],
            Self::Yuletide => [[250, 239, 215], [105, 156, 137], [245, 229, 155], [162, 181, 126]],
            Self::Marble => [[237, 242, 245], [135, 159, 181], [243, 224, 161], [178, 179, 125]],
            Self::Playroom => [[235, 250, 226], [136, 184, 206], [247, 235, 159], [171, 195, 122]],
        };
        let [r, g, b] = colors[2 * usize::from(changed) + usize::from(!light)];
        Color32::from_rgb(r, g, b)
    }
}

struct BoardArt {
    theme: Theme,
    pieces: egui::TextureHandle,
    grain: Option<egui::TextureHandle>,
}

impl BoardArt {
    fn load(ctx: &egui::Context, theme: Theme, bookcloth: &egui::TextureHandle) -> Self {
        let grain = match theme {
            Theme::Stone | Theme::Yuletide => Some(bookcloth.clone()),
            Theme::Folio => Some(load_grain(ctx, "Walnut grain", include_bytes!("../assets/board-walnut.png"))),
            Theme::Marble => Some(load_grain(ctx, "Slate grain", include_bytes!("../assets/board-slate.png"))),
            Theme::Cameo | Theme::Playroom => None,
        };
        Self { theme, pieces: theme.load_pieces(ctx), grain }
    }

    fn paint_square(&self, painter: &egui::Painter, rect: egui::Rect, [col, row]: [usize; 2], changed: bool, selected: bool) {
        let tint = if selected {
            Color32::from_rgb(250, 213, 100)
        } else {
            self.theme.square_tint((col + row) % 2 == 0, changed)
        };
        if let Some(grain) = &self.grain {
            let step = if matches!(self.theme, Theme::Stone | Theme::Yuletide) { 0.5 } else { 0.125 };
            let uv = egui::Rect::from_min_size(egui::pos2(col as f32 * step, row as f32 * step), Vec2::splat(step));
            painter.image(grain.id(), rect, uv, tint);
        } else {
            painter.rect_filled(rect, 0.0, tint);
        }
    }
}

const BOOKCLOTH: &[u8] = include_bytes!("../assets/bookcloth.png");

fn load_grain(ctx: &egui::Context, title: &str, png: &[u8]) -> egui::TextureHandle {
    let gray = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .expect("embedded grain texture must be a valid PNG")
        .into_luma8();
    ctx.load_texture(
        title,
        egui::ColorImage::from_gray([gray.width() as usize, gray.height() as usize], gray.as_raw()),
        egui::TextureOptions::LINEAR_MIRRORED_REPEAT.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
    )
}

/// ChessLib's native File and View menus.
struct MenuBar {
    target: Retained<MenuTarget>,
    items: [Retained<NSMenuItem>; 4],
    panels: [Retained<NSMenuItem>; PANELS.len()],
    themes: [Retained<NSMenuItem>; Theme::ALL.len()],
    fonts: [Retained<NSMenuItem>; Font::ALL.len()],
}

impl MenuBar {
    /// None off the main thread or without winit's menu bar, as in tests.
    fn new(ctx: &egui::Context) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let bar = NSApplication::sharedApplication(mtm).mainMenu()?;
        let target: Retained<MenuTarget> = unsafe { msg_send![super(mtm.alloc::<MenuTarget>().set_ivars((ctx.clone(), Cell::new(None)))), init] };
        let menu = NSMenu::initWithTitle(mtm.alloc(), ns_string!("File"));
        let view = NSMenu::initWithTitle(mtm.alloc(), ns_string!("View"));
        // update enables the items itself; AppKit would enable them whenever the target answers pick:.
        menu.setAutoenablesItems(false);
        view.setAutoenablesItems(false);
        let add = |menu: &NSMenu, title: &NSString, key: &NSString, tag| {
            // SAFETY: pick: is MenuTarget's action method and takes the item as its sender.
            let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), title, Some(sel!(pick:)), key) };
            let receiver: &AnyObject = &target;
            unsafe { item.setTarget(Some(receiver)) };
            item.setTag(tag);
            menu.addItem(&item);
            item
        };
        let import = add(&menu, ns_string!("Import PGN…"), ns_string!("o"), IMPORT);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        // An uppercase key equivalent adds Shift.
        let game = add(&menu, ns_string!("Export Game…"), ns_string!("e"), EXPORT_GAME);
        let results = add(&menu, ns_string!("Export Results…"), ns_string!("E"), EXPORT_RESULTS);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let image = add(&menu, ns_string!("Copy Board Image…"), ns_string!("C"), COPY_IMAGE);
        let theme = NSMenu::initWithTitle(mtm.alloc(), ns_string!("Theme"));
        theme.setAutoenablesItems(false);
        let themes = Theme::ALL.map(|style| {
            add(&theme, &NSString::from_str(style.title()), ns_string!(""), THEMES + style as isize)
        });
        let font = NSMenu::initWithTitle(mtm.alloc(), ns_string!("Font"));
        font.setAutoenablesItems(false);
        let fonts = Font::ALL.map(|f| add(&font, &NSString::from_str(f.title()), ns_string!(""), FONTS + f as isize));
        for submenu in [theme, font] {
            let item = NSMenuItem::new(mtm);
            item.setTitle(&submenu.title());
            item.setSubmenu(Some(&submenu));
            view.addItem(&item);
        }
        view.addItem(&NSMenuItem::separatorItem(mtm));
        let panels = std::array::from_fn(|i| {
            // Separators group the window's sides, the study desk's sections, and the board's.
            if i == MOVES || i == HEADER {
                view.addItem(&NSMenuItem::separatorItem(mtm));
            }
            let key = NSString::from_str(&((i + 1) % 10).to_string());
            add(&view, &NSString::from_str(PANELS[i]), &key, VIEW + i as isize)
        });
        for submenu in [menu, view] {
            let item = NSMenuItem::new(mtm);
            item.setSubmenu(Some(&submenu));
            bar.addItem(&item);
        }
        Some(Self { target, items: [import, game, results, image], panels, themes, fonts })
    }
}

/// The folder chosen with "Library folder…", if any.
pub fn saved_library_folder() -> Option<PathBuf> {
    NSUserDefaults::standardUserDefaults()
        .stringForKey(ns_string!("LibraryFolder"))
        .map(|folder| PathBuf::from(folder.to_string()))
}

#[derive(Clone, Copy)]
enum FolderEdit {
    New(Option<i64>),
    Rename(i64),
}

struct BoardEditor {
    setup: Setup,
    piece: Option<Piece>,
}

impl BoardEditor {
    fn place(&mut self, square: Square, piece: Option<Piece>) {
        if let Some(piece) = piece {
            self.setup.board.set_piece_at(square, piece);
        } else {
            self.setup.board.discard_piece_at(square);
        }
        // A manually changed board no longer has a known last pawn move.
        self.setup.ep_square = None;
        self.setup.halfmoves = 0;
        for (king, rooks, color) in [
            (Square::E1, [Square::A1, Square::H1], Color::White),
            (Square::E8, [Square::A8, Square::H8], Color::Black),
        ] {
            for rook in rooks {
                if self.setup.board.piece_at(king) != Some(color.king())
                    || self.setup.board.piece_at(rook) != Some(color.rook())
                {
                    self.setup.castling_rights.discard(rook);
                }
            }
        }
    }
}

pub struct App {
    board_editor: Option<BoardEditor>,
    play: Option<Play>,
    play_setup: Option<PlaySettings>,
    /// The "Train on mistakes" player field while its dialog is open; the name is kept for next time.
    train_setup: bool,
    practice_setup: Option<PracticeSetup>,
    /// The game awaiting delete confirmation: id and "White — Black".
    delete_game: Option<(i64, String)>,
    /// The move awaiting "Delete from here" confirmation.
    delete_from: Option<usize>,
    /// The folder name dialog: a new folder under the parent (None for top level), or a rename, with the typed name.
    folder_edit: Option<(FolderEdit, String)>,
    /// Folders shown closed in the sidebar tree.
    collapsed: HashSet<i64>,
    /// The folder open when the running import started; its new games are filed there.
    import_folder: Option<i64>,
    /// Another library folder was chosen: start a new app on it once this window has saved and closes.
    relaunch: bool,
    train_player: String,
    /// The text typed into an open "+ Tag" menu.
    tag_draft: String,
    /// The Cmd+P "Jump to game" query, its matches and the highlighted match.
    jump: Option<(String, Vec<library::Row>, usize)>,
    /// The Events list while it replaces the games list: its name filter and every event.
    event_list: Option<(String, Vec<library::EventRow>)>,
    /// The last game id before the running import, so new games can be checked afterwards.
    import_floor: i64,
    /// Imported games still missing details, and the one being filled in (White, Black, Event, Date; true when opened by Edit…).
    missing: Vec<i64>,
    details: Option<(Loaded, [String; 5], bool)>,
    db: rusqlite::Connection,
    path: PathBuf,
    requests: mpsc::Sender<Request>,
    events: mpsc::Sender<Event>,
    receive: mpsc::Receiver<Event>,
    filter: Filter,
    page: Option<Page>,
    cursors: Vec<i64>,
    search_seq: u64,
    load_seq: u64,
    searching: bool,
    loading: bool,
    search_due: Option<Instant>,
    loaded: Option<Loaded>,
    replay: Option<Replay>,
    current: usize,
    scrolled_node: Option<usize>,
    /// Branch points of the open game whose side lines are folded in the move list.
    folded: HashSet<usize>,
    header_icon: egui::TextureHandle,
    bookcloth: egui::TextureHandle,
    board_art: BoardArt,
    flipped: bool,
    sounds_enabled: bool,
    placement_sound: Option<Retained<NSSound>>,
    capture_sound: Option<Retained<NSSound>>,
    slide_sound: Option<Retained<NSSound>>,
    selected_square: Option<Square>,
    /// The node the board last showed and when it changed, so pieces glide from there.
    slide: Option<(usize, Instant)>,
    /// The next position change came from a drag, which already put the piece in place.
    dropped: bool,
    promotion: Vec<Move>,
    board_position: Option<(i64, usize)>,
    engine_path: Option<PathBuf>,
    lc0: Option<PathBuf>,
    analysis: Option<engine::Job>,
    analysis_position: Option<(i64, usize)>,
    /// Engine lines for the current position, sorted by MultiPV rank.
    lines: Vec<engine::Evaluation>,
    engine_lines: usize,
    /// Continuous analysis stops at this depth; 0 searches until stopped.
    engine_max_depth: u32,
    /// The analysis of this position finished (at the max depth, say), so continuous analysis waits for the position to change.
    analysis_done: bool,
    engine_settings_open: bool,
    /// The line tree is open; true once it has scrolled to the current move.
    line_tree: Option<bool>,
    /// Height of the move list, set by dragging the rule below it.
    moves_height: f32,
    full_move_tree: bool,
    /// Widths of the library and notebook panels, set by dragging their inner edges.
    library_width: f32,
    notebook_width: f32,
    analysis_error: Option<String>,
    continuous: bool,
    review_job: Option<engine::Job>,
    review_game: Option<i64>,
    review_progress: (usize, usize),
    review_error: Option<String>,
    /// The open game has edits that are not saved yet; only Save (⌘S) writes them.
    dirty: bool,
    /// The action waiting on the "Save changes?" dialog.
    leaving: Option<Leave>,
    status: (String, Instant),
    error: Option<String>,
    importing: bool,
    /// Open the newest game when the running import finishes (set by Save to library).
    open_imported: bool,
    exporting: bool,
    menu_bar: Option<MenuBar>,
    font: Font,
    /// Which of `PANELS` are on screen; View toggles them.
    shown: [bool; PANELS.len()],
    /// Copy Board Image: whether its dialog is open.
    board_image: bool,
    /// The window's OpenGL context, which Copy Board Image renders with off screen.
    gl: Option<Arc<eframe::glow::Context>>,
    /// Copy GIF's encoding, off the UI thread: the file name and the GIF.
    gif: Option<std::thread::JoinHandle<Result<(String, Vec<u8>), String>>>,
    /// What the board image includes, in the order of `IMAGE_PARTS`.
    image_parts: [bool; 6],
    progress: ImportStats,
    cancel: Arc<AtomicBool>,
}
impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, path: PathBuf, db: rusqlite::Connection) -> Self {
        let ctx = &cc.egui_ctx;
        // Pin light: style() and set_style() act on the active theme, so a dark-mode Mac
        // would otherwise receive this styling in the unused slot.
        ctx.set_theme(egui::ThemePreference::Light);
        let mut style = (*ctx.style()).clone();
        let v = &mut style.visuals;
        v.panel_fill = PAPER;
        v.override_text_color = Some(INK);
        v.selection.bg_fill = Color32::from_rgb(208, 220, 188);
        v.selection.stroke = egui::Stroke::new(1.0_f32, GREEN);
        v.hyperlink_color = RIBBON;
        v.faint_bg_color = Color32::from_rgb(240, 228, 208);
        v.extreme_bg_color = Color32::from_rgb(253, 248, 238);
        v.window_fill = PAPER;
        v.window_stroke = egui::Stroke::new(1.0_f32, BEVEL);
        v.window_corner_radius = egui::CornerRadius::same(8);
        v.window_shadow = egui::Shadow { offset: [0, 10], blur: 28, spread: 0, color: Color32::from_black_alpha(70) };
        v.popup_shadow = egui::Shadow { offset: [0, 4], blur: 12, spread: 0, color: Color32::from_black_alpha(50) };
        // Ivory keys with a carved bevel edge; pressed keys sink into the fold shadow.
        let w = &mut v.widgets;
        w.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, FOLD);
        w.inactive.weak_bg_fill = Color32::from_rgb(250, 243, 231);
        w.inactive.bg_fill = Color32::from_rgb(236, 224, 204);
        w.inactive.bg_stroke = egui::Stroke::new(1.0_f32, BEVEL);
        w.hovered.weak_bg_fill = Color32::from_rgb(255, 250, 240);
        w.hovered.bg_fill = Color32::from_rgb(240, 229, 210);
        w.hovered.bg_stroke = egui::Stroke::new(1.0_f32, Color32::from_rgb(160, 136, 100));
        w.active.weak_bg_fill = Color32::from_rgb(228, 213, 188);
        w.active.bg_fill = FOLD;
        w.active.bg_stroke = egui::Stroke::new(1.0_f32, Color32::from_rgb(140, 116, 82));
        w.open.weak_bg_fill = Color32::from_rgb(240, 229, 210);
        w.open.bg_stroke = egui::Stroke::new(1.0_f32, BEVEL);
        for state in [&mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
            state.corner_radius = egui::CornerRadius::same(6);
        }
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(12.0, 7.0);
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
        ctx.set_style(style);
        let defaults = NSUserDefaults::standardUserDefaults();
        let font = defaults.stringForKey(ns_string!("Font")).map(|name| name.to_string());
        let font = Font::ALL.into_iter().find(|f| Some(f.title()) == font.as_deref()).unwrap_or(Font::Inter);
        font.apply(ctx);
        let icon = image::load_from_memory_with_format(
            include_bytes!("../assets/header-icon.png"),
            image::ImageFormat::Png,
        )
        .expect("embedded header icon must be a valid PNG")
        .into_rgba8();
        let header_icon = ctx.load_texture(
            "ChessLib header icon",
            egui::ColorImage::from_rgba_unmultiplied(
                [icon.width() as usize, icon.height() as usize],
                icon.as_raw(),
            ),
            egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
        );
        let [theme, pieces, board] = [ns_string!("Theme"), ns_string!("PieceSet"), ns_string!("BoardTheme")]
            .map(|key| defaults.stringForKey(key).map(|name| name.to_string()));
        let theme = Theme::from_preferences(theme.as_deref(), pieces.as_deref(), board.as_deref());
        let bookcloth = load_grain(ctx, "board bookcloth", BOOKCLOTH);
        let board_art = BoardArt::load(ctx, theme, &bookcloth);
        let (requests, events, receive) = library::worker(path.clone(), ctx.clone());
        let mut app = Self {
            board_editor: None,
            play: None,
            play_setup: None,
            train_setup: false,
            practice_setup: None,
            delete_game: None,
            delete_from: None,
            folder_edit: None,
            collapsed: HashSet::new(),
            import_folder: None,
            relaunch: false,
            train_player: String::new(),
            tag_draft: String::new(),
            jump: None,
            event_list: None,
            import_floor: 0,
            missing: Vec::new(),
            details: None,
            db,
            path,
            requests,
            events,
            receive,
            filter: Filter::default(),
            page: None,
            cursors: vec![i64::MAX],
            search_seq: 0,
            load_seq: 0,
            searching: false,
            loading: false,
            search_due: None,
            loaded: None,
            replay: None,
            current: 0,
            scrolled_node: None,
            folded: HashSet::new(),
            header_icon,
            bookcloth,
            board_art,
            flipped: false,
            sounds_enabled: !NSUserDefaults::standardUserDefaults()
                .boolForKey(ns_string!("MuteBoardSounds")),
            placement_sound: BoardSound::Placement.load(),
            capture_sound: BoardSound::Capture.load(),
            slide_sound: BoardSound::Slide.load(),
            selected_square: None,
            slide: None,
            dropped: false,
            promotion: vec![],
            board_position: None,
            engine_path: engine::discover(),
            lc0: engine::lc0(),
            analysis: None,
            analysis_position: None,
            lines: vec![],
            engine_lines: match NSUserDefaults::standardUserDefaults().integerForKey(ns_string!("EngineLines")) {
                n if n < 1 => 3,
                n => (n as usize).min(5),
            },
            engine_max_depth: NSUserDefaults::standardUserDefaults().integerForKey(ns_string!("EngineMaxDepth")).clamp(0, 99) as u32,
            analysis_done: false,
            full_move_tree: false,
            moves_height: match NSUserDefaults::standardUserDefaults().doubleForKey(ns_string!("MovesHeight")) {
                h if h < 80.0 => 0.0,
                h => h as f32,
            },
            library_width: saved_width(ns_string!("LibraryWidth"), 302.0),
            notebook_width: saved_width(ns_string!("NotebookWidth"), 310.0),
            analysis_error: None,
            continuous: false,
            engine_settings_open: false,
            line_tree: None,
            review_job: None,
            review_game: None,
            review_progress: (0, 0),
            review_error: None,
            dirty: false,
            leaving: None,
            status: (String::new(), Instant::now()),
            error: None,
            importing: false,
            open_imported: false,
            exporting: false,
            menu_bar: MenuBar::new(&cc.egui_ctx),
            font,
            shown: {
                let hidden = NSUserDefaults::standardUserDefaults().integerForKey(ns_string!("HiddenPanels"));
                std::array::from_fn(|i| hidden & (1 << i) == 0)
            },
            board_image: false,
            gl: cc.gl.clone(),
            gif: None,
            image_parts: {
                let hidden = NSUserDefaults::standardUserDefaults().integerForKey(ns_string!("BoardImageHidden"));
                std::array::from_fn(|i| hidden & (1 << i) == 0)
            },
            progress: ImportStats::default(),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        app.refresh(false);
        quit_by_closing();
        app
    }
    fn refresh(&mut self, reset: bool) {
        if reset {
            self.cursors = vec![i64::MAX];
        }
        self.search_seq += 1;
        self.searching = true;
        if self
            .requests
            .send(Request::Search(
                self.search_seq,
                self.filter.clone(),
                *self.cursors.last().unwrap(),
            ))
            .is_err()
        {
            self.error = Some("The library worker stopped. Restart the app.".into());
            self.searching = false;
        }
        self.search_due = None;
    }
    fn save(&mut self) -> bool {
        // Play games and the analysis board (id -1) are not library rows.
        if self.play.is_some() || self.loaded.as_ref().is_some_and(|l| l.id < 0) {
            self.dirty = false;
            return true;
        }
        if !self.dirty {
            return true;
        }
        if let Some(loaded) = &self.loaded {
            match library::save(&self.db, loaded) {
                Ok(()) => {
                    self.dirty = false;
                    self.status = ("Study work saved on this Mac".into(), Instant::now());
                    self.refresh(false);
                }
                Err(e) => {
                    self.error = Some(format!(
                        "Changes have not been saved: {e}. Your edits remain open; retry Save."
                    ));
                    return false;
                }
            }
        }
        true
    }
    /// Unsaved edits to a library game; the analysis board and play games are never saved this way.
    fn pending(&self) -> bool {
        self.dirty && self.play.is_none() && self.loaded.as_ref().is_some_and(|l| l.id >= 0)
    }
    /// True when nothing is unsaved; otherwise holds `then` for the "Save changes?" dialog to run.
    fn leave(&mut self, then: Leave) -> bool {
        if !self.pending() {
            return true;
        }
        self.leaving = Some(then);
        false
    }
    /// Reopens the open game as last saved, staying on the same move when it still exists.
    fn discard(&mut self) {
        let Some(id) = self.loaded.as_ref().map(|l| l.id).filter(|&id| id >= 0) else { return };
        let loaded = match library::load(&self.db, id) {
            Ok(loaded) => loaded,
            Err(e) => {
                self.error = Some(format!("Could not reopen the saved game: {e}"));
                return;
            }
        };
        let mut path = vec![];
        if let Some(replay) = &self.replay {
            let mut node = self.current;
            while let Some(parent) = replay.nodes[node].parent {
                path.push(replay.nodes[node].san.clone());
                node = parent;
            }
        }
        self.replay = loaded.game.replay().ok();
        self.current = 0;
        if let Some(replay) = &self.replay {
            for san in path.iter().rev() {
                match replay.nodes[self.current].children.iter().find(|&&c| replay.nodes[c].san == *san) {
                    Some(&child) => self.current = child,
                    None => break,
                }
            }
        }
        self.flipped = loaded.game.flipped;
        self.board_position = Some((id, self.current));
        self.loaded = Some(loaded);
        self.scrolled_node = None;
        self.folded.clear();
        self.dirty = false;
        self.status = ("Changes discarded".into(), Instant::now());
    }
    /// Saves a game-level change (star, tags, flip) at once, leaving pending study edits unsaved.
    fn save_meta(&mut self, change: impl Fn(&mut Loaded)) {
        let Some(loaded) = &mut self.loaded else { return };
        change(loaded);
        let id = loaded.id;
        if !self.dirty {
            self.dirty = true;
            self.save();
        } else if self.pending() {
            // Change the stored copy too, so a later Discard keeps it.
            let saved = library::load(&self.db, id).and_then(|mut stored| {
                change(&mut stored);
                library::save(&self.db, &stored)
            });
            match saved {
                Ok(()) => self.refresh(false),
                Err(e) => self.error = Some(format!("Could not save the change: {e}")),
            }
        }
    }
    fn select(&mut self, id: i64) {
        if self.loaded.as_ref().is_some_and(|g| g.id == id) {
            self.load_seq += 1;
            self.loading = false;
            return;
        }
        if !self.leave(Leave::Select(id)) {
            return;
        }
        self.load_seq += 1;
        self.loading = true;
        if self
            .requests
            .send(Request::Load(self.load_seq, id))
            .is_err()
        {
            self.loading = false;
            self.error = Some("The library worker stopped.".into());
        }
    }
    fn delete(&mut self, id: i64) {
        if let Err(e) = library::delete(&self.db, id) {
            self.error = Some(format!("Could not delete game: {e}"));
            return;
        }
        // Close the game if it is open so nothing saves edits to a deleted row.
        if self.loaded.as_ref().is_some_and(|g| g.id == id) {
            self.loaded = None;
            self.replay = None;
            self.current = 0;
            self.dirty = false;
        }
        self.missing.retain(|&m| m != id);
        self.status = ("Game deleted".into(), Instant::now());
        self.refresh(false);
    }
    fn edit_details(&mut self, id: i64, editing: bool) {
        // The dialog saves its own copy from the database, so unsaved study edits stay unsaved.
        match library::load(&self.db, id) {
            Ok(loaded) => {
                let known = |key: &str| {
                    let v = loaded.game.tag(key);
                    if v.is_empty() || v.starts_with('?') { String::new() } else { v.to_owned() }
                };
                let fields = [known("Title"), known("White"), known("Black"), known("Event"), known("Date")];
                self.details = Some((loaded, fields, editing));
            }
            Err(e) => self.error = Some(format!("Could not open game: {e}")),
        }
    }
    /// The filter menu's folder tree, with a submenu for each folder's actions.
    fn folder_tree(&mut self, ui: &mut egui::Ui, folders: &[library::Folder]) {
        enum Action { Select(i64), New(Option<i64>), Rename(i64, String), Delete(i64, Option<i64>) }
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Folders").small().color(MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if keyed(ui.small_button("+ New"), CMD_SHIFT, egui::Key::N, "New top-level folder") {
                    action = Some(Action::New(None));
                }
            });
        });
        if folders.is_empty() {
            ui.small("No folders yet.");
        }
        let row_height = 26.0;
        let row_gap = 2.0;
        egui::ScrollArea::vertical()
            .id_salt("folders")
            .max_height(12.0 * row_height + 11.0 * row_gap)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = row_gap;
                let width = ui.available_width();
                for (depth, folder) in folder_rows(folders, &self.collapsed) {
                    ui.push_id(folder.id, |ui| {
                        let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_height), egui::Sense::hover());
                        if !ui.is_rect_visible(row) {
                            return;
                        }
                        let indent = (depth as f32 * 14.0).min(width / 3.0);
                        let toggle_rect = egui::Rect::from_x_y_ranges(
                            row.left() + indent..=row.left() + indent + 14.0, row.y_range(),
                        );
                        let actions_rect = egui::Rect::from_x_y_ranges(row.right() - 26.0..=row.right(), row.y_range());
                        let rect = egui::Rect::from_x_y_ranges(toggle_rect.right()..=actions_rect.left(), row.y_range());
                        let painter = ui.painter();
                        if folders.iter().any(|f| f.parent == Some(folder.id)) {
                            let open = !self.collapsed.contains(&folder.id);
                            let toggle = ui.interact(toggle_rect, ui.id().with("toggle"), egui::Sense::click());
                            toggle.widget_info(|| egui::WidgetInfo::labeled(
                                egui::WidgetType::Button, ui.is_enabled(),
                                format!("{} {}", if open { "Collapse" } else { "Expand" }, folder.name),
                            ));
                            let color = if toggle.hovered() || toggle.has_focus() { INK } else { MUTED };
                            triangle(painter, toggle.rect.center(), open, color);
                            if toggle.clicked() && !self.collapsed.remove(&folder.id) {
                                self.collapsed.insert(folder.id);
                            }
                        }

                        let response = ui.interact(rect, ui.id().with("select"), egui::Sense::click());
                        let selected = self.filter.folder == Some(folder.id);
                        response.widget_info(|| egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, &folder.name,
                        ));
                        if selected || response.has_focus() {
                            painter.rect(rect, 6, ui.visuals().selection.bg_fill, ui.visuals().selection.stroke, egui::StrokeKind::Inside);
                        } else if response.hovered() {
                            painter.rect_filled(rect, 6, ui.visuals().faint_bg_color);
                        }
                        let count = card_text(painter, &folder.games.to_string(), 12.0, MUTED, f32::INFINITY, 1);
                        let name = card_text(painter, &folder.name, 14.0, INK, rect.width() - count.size().x - 24.0, 1);
                        if name.elided {
                            response.clone().on_hover_text(&folder.name);
                        }
                        painter.galley(rect.left_center() + Vec2::new(8.0, -name.size().y / 2.0), name, INK);
                        painter.galley(rect.right_center() - Vec2::new(8.0 + count.size().x, count.size().y / 2.0), count, MUTED);
                        if response.clicked() {
                            action = Some(Action::Select(folder.id));
                        }

                        let actions = ui.interact(
                            actions_rect.intersect(ui.clip_rect()), ui.id().with("actions"), egui::Sense::click(),
                        );
                        let label = format!("Actions for {}", folder.name);
                        actions.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &label));
                        if actions.hovered() || actions.has_focus() {
                            painter.rect_filled(actions_rect.shrink(2.0), 5, ui.visuals().faint_bg_color);
                        }
                        triangle(painter, actions_rect.center(), false, MUTED);
                        egui::containers::menu::SubMenu::new().show(ui, &actions.on_hover_text(label), |ui| {
                            if ui.button("New subfolder…").clicked() {
                                action = Some(Action::New(Some(folder.id)));
                            }
                            if ui.button("Rename…").clicked() {
                                action = Some(Action::Rename(folder.id, folder.name.clone()));
                            }
                            if ui.button("Delete folder").on_hover_text("Its games and subfolders move up one level; no games are deleted.").clicked() {
                                action = Some(Action::Delete(folder.id, folder.parent));
                            }
                            if matches!(action, Some(Action::New(_) | Action::Rename(_, _) | Action::Delete(_, _))) {
                                ui.close();
                            }
                        });
                    });
                }
            });
        match action {
            Some(Action::Select(id)) => {
                // Clicking the open folder again shows every folder's games.
                self.filter.folder = (self.filter.folder != Some(id)).then_some(id);
                self.event_list = None;
                self.refresh(true);
            }
            Some(Action::New(parent)) => {
                self.folder_edit = Some((FolderEdit::New(parent), String::new()));
                ui.close();
            }
            Some(Action::Rename(id, name)) => {
                self.folder_edit = Some((FolderEdit::Rename(id), name));
                ui.close();
            }
            Some(Action::Delete(id, parent)) => {
                match library::delete_folder(&self.db, id) {
                    Ok(()) if self.filter.folder == Some(id) => self.filter.folder = parent,
                    Ok(()) => {}
                    Err(e) => self.error = Some(format!("Could not delete the folder: {e}")),
                }
                self.refresh(true);
            }
            None => {}
        }
    }
    fn move_games(&mut self, id: Option<i64>, folder: Option<i64>) {
        match library::move_games(&self.db, &self.filter, id, folder) {
            Ok(1) => self.status = ("Moved 1 game".into(), Instant::now()),
            Ok(n) => self.status = (format!("Moved {n} games"), Instant::now()),
            Err(e) => self.error = Some(format!("Could not move games: {e}")),
        }
        self.refresh(false);
    }
    /// Switches to the library in a chosen folder: remembers it, then quits so main() reopens the app on it.
    fn choose_library_folder(&mut self, ctx: &egui::Context) {
        if !self.leave(Leave::LibraryFolder) {
            return;
        }
        let Some(folder) = rfd::FileDialog::new()
            .set_title("Choose the folder for your library")
            .set_directory(self.path.parent().unwrap_or(&self.path))
            .pick_folder()
        else {
            return;
        };
        let path = folder.join(LIBRARY_FILE);
        if path == self.path {
            return;
        }
        // Opening creates or upgrades the library, so a folder that cannot hold one fails here, not after the restart.
        if let Err(e) = library::open(&path) {
            self.error = Some(format!("Cannot use {} as a library: {e}", path.display()));
            return;
        }
        // SAFETY: an NSString is a property-list value, which is all user defaults require.
        unsafe {
            NSUserDefaults::standardUserDefaults()
                .setObject_forKey(Some(&NSString::from_str(&folder.to_string_lossy())), ns_string!("LibraryFolder"));
        }
        self.relaunch = true;
        self.status = (format!("Reopening on {}", path.display()), Instant::now());
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
    fn import_files(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        if paths.is_empty() || !self.begin_import() {
            return;
        }
        library::start_import(
            self.path.clone(),
            paths,
            self.events.clone(),
            ctx.clone(),
            self.cancel.clone(),
        );
    }
    /// Marks an import as running; false when one already is.
    fn begin_import(&mut self) -> bool {
        if self.importing {
            return false;
        }
        self.importing = true;
        self.import_floor = library::last_id(&self.db).unwrap_or(i64::MAX);
        self.import_folder = self.filter.folder;
        self.progress = ImportStats::default();
        self.cancel = Arc::new(AtomicBool::new(false));
        true
    }
    /// Downloads a lichess game off the UI thread, imports it, and opens it.
    fn import_lichess(&mut self, id: String, ctx: &egui::Context) {
        if !self.begin_import() {
            return;
        }
        self.open_imported = true;
        self.status = ("Downloading the game from lichess…".into(), Instant::now());
        let (db, events, ctx, cancel) = (self.path.clone(), self.events.clone(), ctx.clone(), self.cancel.clone());
        std::thread::spawn(move || {
            let path = std::env::temp_dir().join("chesslib-lichess.pgn");
            // curl ships with macOS, so no HTTP library is needed; the id is checked alphanumeric, so the URL is safe.
            let fetched = std::process::Command::new("curl")
                .args(["-fsSL", "--max-time", "20", "-o"])
                .arg(&path)
                .arg(format!("https://lichess.org/game/export/{id}"))
                .output();
            match fetched {
                Ok(out) if out.status.success() => library::start_import(db, vec![path], events, ctx, cancel),
                result => {
                    let why = match result {
                        Ok(out) => String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                        Err(e) => e.to_string(),
                    };
                    let _ = events.send(Event::Imported(Err(anyhow::anyhow!("could not download lichess game {id} ({why})"))));
                    ctx.request_repaint();
                }
            }
        });
    }
    fn choose_import(&mut self, ctx: &egui::Context) {
        if self.importing {
            return;
        }
        if let Some(paths) = rfd::FileDialog::new()
            .add_filter("Chess games", &["pgn"])
            .set_title("Import PGN files")
            .pick_files()
        {
            self.import_files(paths, ctx);
        }
    }
    /// Whether the File menu item with `tag` can run: no dialog open, nothing of its kind already
    /// running, and for Export Game…, a game open outside play.
    fn file_item_enabled(&self, ctx: &egui::Context, tag: isize) -> bool {
        ctx.memory(|m| m.allows_interaction(egui::LayerId::background()))
            && match tag {
                IMPORT => !self.importing,
                EXPORT_GAME => !self.exporting && self.loaded.is_some() && self.play.is_none(),
                COPY_IMAGE => self.replay.is_some(),
                _ => !self.exporting,
            }
    }
    fn export(&mut self, current: bool) {
        // Export reads the library, so unsaved edits are saved or discarded first.
        if self.exporting || !self.leave(Leave::Export(current)) {
            return;
        }
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("PGN", &["pgn"])
            .set_file_name(if current { "game.pgn" } else { "library.pgn" })
            .save_file()
        {
            let db = std::fs::canonicalize(&self.path).unwrap_or(self.path.clone());
            let target = std::fs::canonicalize(&path).unwrap_or(path.clone());
            if target == db
                || target == format!("{}-wal", db.display())
                || target == format!("{}-shm", db.display())
            {
                self.error = Some("Choose a PGN file, not the library database.".into());
                return;
            }
            let (filter, id) = if current {
                (Filter::default(), self.loaded.as_ref().map(|g| g.id))
            } else {
                (self.filter.clone(), None)
            };
            self.exporting = true;
            if self
                .requests
                .send(Request::Export(filter, id, path))
                .is_err()
            {
                self.exporting = false;
                self.error = Some("The library worker stopped.".into());
            }
        }
    }
    fn events(&mut self) {
        while let Ok(event) = self.receive.try_recv() {
            match event {
                Event::Page(seq, result) if seq == self.search_seq || seq == 0 => {
                    self.searching = false;
                    match result {
                        Ok(page) => self.page = Some(page),
                        Err(e) => self.error = Some(format!("Could not search library: {e}")),
                    }
                }
                Event::Loaded(seq, result) if seq == self.load_seq => {
                    self.loading = false;
                    // Leaving already asked about edits; save any typed while the next game was loading rather than lose them.
                    if !self.save() {
                        continue;
                    }
                    match result {
                        Ok(loaded) => {
                            match loaded.game.replay() {
                                Ok(replay) => {
                                    self.replay = Some(replay);
                                    self.folded.clear();
                                }
                                Err(e) => {
                                    self.replay = None;
                                    self.error = Some(format!(
                                        "Cannot display this game: {e}. It is still available for export."
                                    ));
                                }
                            }
                            self.flipped = loaded.game.flipped;
                            // Opened from a tag filter: start at the first position carrying that tag.
                            self.current = self.filter.tag.as_ref().and_then(|tag| {
                                let (node, _) = loaded.game.position_labels.iter().find(|(_, names)| names.contains(tag))?;
                                self.replay.as_ref()?.nodes.get(*node)?.position.as_ref()?;
                                Some(*node)
                            }).unwrap_or(0);
                            self.loaded = Some(loaded);
                            self.scrolled_node = None;
                            self.dirty = false;
                        }
                        Err(e) => self.error = Some(format!("Could not open game: {e}")),
                    }
                }
                Event::Progress(stats) => self.progress = stats,
                Event::Imported(result) => {
                    self.importing = false;
                    // Also after a stop or an error, so completed batches land in the folder too.
                    if let Some(folder) = self.import_folder
                        && let Err(e) = library::file_imported(&self.db, self.import_floor, folder)
                    {
                        self.error = Some(format!("Imported games could not be put in the folder: {e}"));
                    }
                    match result {
                        Ok(stats) => {
                            self.status = (format!(
                                "{} · {} added · {} duplicates skipped",
                                if stats.cancelled {
                                    "Import stopped"
                                } else {
                                    "Import complete"
                                },
                                stats.imported,
                                stats.duplicates
                            ), Instant::now());
                        }
                        Err(e) => {
                            self.error = Some(format!(
                                "Import stopped: {e:#}. Completed batches are retained; importing again skips duplicates."
                            ))
                        }
                    }
                    self.missing = library::missing_details(&self.db, self.import_floor).unwrap_or_default();
                    self.refresh(true);
                    // A duplicate adds nothing, so the board stays open.
                    if std::mem::take(&mut self.open_imported)
                        && let Ok(id) = library::last_id(&self.db)
                        && id > self.import_floor
                    {
                        self.select(id);
                    }
                }
                Event::Exported(result) => {
                    self.exporting = false;
                    match result {
                        Ok(n) => self.status = (format!("Exported {n} games with notes"), Instant::now()),
                        Err(e) => self.error = Some(format!("Export failed: {e}")),
                    }
                }
                _ => {}
            }
        }
    }
    fn library_filters(&mut self, ui: &mut egui::Ui, folders: &[library::Folder]) {
        ui.set_width(280.0);
        self.folder_tree(ui, folders);
        if ui.should_close() {
            return;
        }
        ui.separator();
        ui.label(RichText::new("Tags").small().color(MUTED));
        let mut chosen = None;
        egui::ScrollArea::vertical().id_salt("tags").max_height(84.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                let mut visible = false;
                if let Some(page) = &self.page {
                    for (name, games) in &page.labels {
                        let selected = self.filter.tag.as_ref() == Some(name);
                        if *games > 0 || selected {
                            visible = true;
                            if tag_chip(ui, name, Some(&games.to_string()), selected).clicked() {
                                chosen = Some(name.clone());
                            }
                        }
                    }
                }
                if !visible {
                    ui.small("No tagged games in this view.");
                }
            });
        });
        if let Some(name) = chosen {
            self.filter.tag = (self.filter.tag.as_ref() != Some(&name)).then_some(name);
            self.event_list = None;
            self.refresh(true);
        }
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        drag_panel_width(ctx, "library", true, &mut self.library_width, 240.0..=640.0, ns_string!("LibraryWidth"));
        egui::SidePanel::left("library")
            .exact_width(self.library_width)
            .resizable(true)
            .show_separator_line(true)
            .frame(egui::Frame::new().fill(LIBRARY_DESK).inner_margin(egui::Margin::symmetric(20, 24)))
            .show(ctx, |ui| {
                let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(ui.max_rect()));
                ui.spacing_mut().item_spacing = Vec2::new(7.0, 14.0);
                ui.spacing_mut().button_padding = Vec2::new(7.0, 4.0);
                {
                    let visuals = ui.visuals_mut();
                    visuals.widgets.noninteractive.bg_stroke.color = LIBRARY_RULE;
                    visuals.widgets.inactive.bg_stroke.color = LIBRARY_RULE;
                    visuals.widgets.inactive.weak_bg_fill = LIBRARY_FIELD;
                    visuals.extreme_bg_color = LIBRARY_FIELD;
                }
                ui.label(RichText::new("YOUR LIBRARY").font(desk_bold(12.0)).extra_letter_spacing(1.1).color(MUTED));
                let (total, all, more) = self.page.as_ref().map(|p| (p.total, p.all, p.more)).unwrap_or_default();
                let folders = self.page.as_ref().map(|p| p.folders.clone()).unwrap_or_default();
                let pending = self.searching || self.search_due.is_some();
                ui.horizontal(|ui| {
                    let listing_events = self.event_list.is_some();
                    ui.label(RichText::new(if listing_events { "Events" } else { "Games" }).font(desk_bold(21.0)));
                    if self.page.is_some() && !listing_events {
                        egui::Frame::new().fill(Color32::from_rgb(215, 205, 186)).corner_radius(4)
                            .inner_margin(egui::Margin::symmetric(7, 2))
                            .show(ui, |ui| ui.label(RichText::new(total.to_string()).font(desk_bold(13.0)))).response
                            .on_hover_text(format!("{all} games in the library"));
                    }
                    if pending {
                        ui.add(egui::Spinner::new().size(12.0));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (button, _) = egui::containers::menu::MenuButton::from_button(
                            egui::Button::new(RichText::new("⋯").size(19.0)).frame(false),
                        ).ui(ui, |ui| {
                            if ui.button(if listing_events { "Back to games" } else { "Browse events" }).clicked() {
                                if listing_events {
                                    self.event_list = None;
                                } else {
                                    match library::events(&self.db) {
                                        Ok(events) => self.event_list = Some((String::new(), events)),
                                        Err(e) => self.error = Some(format!("Could not list events: {e}")),
                                    }
                                }
                                ui.close();
                            }
                            egui::containers::menu::SubMenuButton::new("Folders and tags")
                                .config(egui::containers::menu::MenuConfig::new()
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside))
                                .ui(ui, |ui| self.library_filters(ui, &folders));
                            ui.separator();
                            let button = ui
                                .add_enabled(!self.importing && !self.exporting, egui::Button::new("Library folder…"))
                                .on_hover_text(self.path.display().to_string());
                            if button.clicked() {
                                ui.close();
                                self.choose_library_folder(ctx);
                            }
                            ui.add_enabled_ui(total > 0 && !pending && self.event_list.is_none(), |ui| {
                                ui.menu_button("Move all to folder", |ui| {
                                    ui.small(format!("Moves all {total} matching games"));
                                    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                                        if let Some(folder) = folder_picker(ui, &folders) {
                                            self.move_games(None, folder);
                                            ui.close();
                                        }
                                    });
                                });
                            });
                        });
                        button.on_hover_text("Library actions");
                    });
                });

                ui.add_space(3.0);
                let (query, events) = match &mut self.event_list {
                    Some((query, _)) => (query, true),
                    None => (&mut self.filter.query, false),
                };
                if library_search(ui, query, events).changed() && !events {
                    self.search_due = Some(Instant::now());
                }

                let tab_width = ui.available_width() / 2.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let listing = self.event_list.is_some();
                    if library_tab(ui, tab_width, false, !self.filter.starred && !listing).clicked() {
                        self.filter.starred = false;
                        self.filter.folder = None;
                        self.filter.tag = None;
                        self.event_list = None;
                        self.refresh(true);
                    }
                    if library_tab(ui, tab_width, true, self.filter.starred && !listing).clicked() {
                        self.filter.starred = true;
                        self.event_list = None;
                        self.refresh(true);
                    }
                });

                if self.event_list.is_none() {
                    let sources = self.page.as_ref().map(|p| p.sources.as_slice()).unwrap_or_default();
                    if library_source(ui, &mut self.filter.source, sources) {
                        self.refresh(true);
                    }
                    let folder = self.filter.folder.and_then(|id| folders.iter().find(|f| f.id == id));
                    if folder.is_some() || self.filter.tag.is_some() || self.filter.event.is_some() {
                        let mut changed = false;
                        ui.horizontal_wrapped(|ui| {
                            if let Some(folder) = folder
                                && library_filter_chip(ui, "Folder", &folder.name)
                            {
                                self.filter.folder = None;
                                changed = true;
                            }
                            if let Some(tag) = &self.filter.tag
                                && library_filter_chip(ui, "Tag", tag)
                            {
                                self.filter.tag = None;
                                changed = true;
                            }
                            if let Some(event) = &self.filter.event
                                && library_filter_chip(ui, "Event", event_name(event))
                            {
                                self.filter.event = None;
                                changed = true;
                            }
                        });
                        if changed {
                            self.refresh(true);
                        }
                    }
                }

                if let Some((query, events)) = &mut self.event_list {
                    let needle = query.to_lowercase();
                    let shown: Vec<_> = events
                        .iter()
                        .filter(|e| e.name.to_lowercase().contains(&needle))
                        .collect();
                    if shown.is_empty() {
                        ui.label(RichText::new(if events.is_empty() {
                            "No events yet."
                        } else {
                            "No matching events."
                        }).color(MUTED));
                    }
                    let mut chosen = None;
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        egui::ScrollArea::vertical().id_salt("events").show_rows(
                            ui, EVENT_ROW_HEIGHT, shown.len(), |ui, range| {
                                for event in &shown[range] {
                                    let selected = self.filter.event.as_ref() == Some(&event.name);
                                    if event_row(ui, event, selected).clicked() {
                                        chosen = Some(event.name.clone());
                                    }
                                }
                            },
                        );
                    });
                    if let Some(name) = chosen {
                        self.filter.event = Some(name);
                        self.event_list = None;
                        self.refresh(true);
                    }
                    return;
                }

                let rows = self.page.as_ref().map(|p| p.rows.clone()).unwrap_or_default();
                let paginated = self.cursors.len() > 1 || more;
                let list = (
                    "games", self.cursors.last(), &self.filter.query, &self.filter.source,
                    self.filter.starred, &self.filter.event, self.filter.folder, &self.filter.tag,
                );
                egui::ScrollArea::vertical()
                    .id_salt(list)
                    .max_height(ui.available_height() - if paginated { 34.0 } else { 0.0 })
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 9.0;
                        if rows.is_empty() && !self.searching {
                            ui.add_space(24.0);
                            ui.label(if self.page.as_ref().is_some_and(|p| p.all > 0) {
                                "No matching games."
                            } else {
                                "Import a PGN to get started."
                            });
                        }
                        for row in rows {
                            let selected = self.loaded.as_ref().is_some_and(|g| g.id == row.id);
                            let response = game_row(ui, &row, selected);
                            if response.clicked() {
                                self.select(row.id);
                            }
                            response.context_menu(|ui| {
                                if ui.button("Edit…").clicked() {
                                    self.edit_details(row.id, true);
                                    ui.close();
                                }
                                if ui.button("Train on this game").clicked() {
                                    self.start_training(Some(row.id));
                                    ui.close();
                                }
                                ui.menu_button("Move to folder", |ui| {
                                    if let Some(folder) = folder_picker(ui, &folders) {
                                        self.move_games(Some(row.id), folder);
                                        ui.close();
                                    }
                                });
                                ui.separator();
                                if ui
                                    .add_enabled(self.play.is_none(), egui::Button::new("Delete…"))
                                    .on_disabled_hover_text("Finish the game or training first.")
                                    .clicked()
                                {
                                    let name = |s: &str| if s.is_empty() { "?".to_owned() } else { s.to_owned() };
                                    let label = if row.title.is_empty() { format!("{}  —  {}", name(&row.white), name(&row.black)) } else { row.title.clone() };
                                    self.delete_game = Some((row.id, label));
                                    ui.close();
                                }
                            });
                        }
                    });
                if paginated {
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                        ui.horizontal(|ui| {
                            if keyed(ui.add_enabled(self.cursors.len() > 1 && !self.searching, egui::Button::new("← Back")), CMD, egui::Key::OpenBracket, "") {
                                self.cursors.pop();
                                self.refresh(false);
                            }
                            ui.small(format!("Page {}", self.cursors.len()));
                            if keyed(ui.add_enabled(more && !self.searching, egui::Button::new("Next →")), CMD, egui::Key::CloseBracket, "")
                                && let Some(last) = self.page.as_ref().and_then(|p| p.rows.last())
                            {
                                self.cursors.push(last.id);
                                self.refresh(false);
                            }
                        });
                    });
                }
            });
    }
    fn play(&mut self, movement: Move) {
        if self.loading {
            return;
        }
        if self.practising() {
            self.selected_square = None;
            self.promotion.clear();
            let before = self.current;
            self.with_practice(|p, db, game, board, at| p.try_move(db, game, board, at, movement, Instant::now()));
            // A rejected move changes nothing, so its drag must not skip the glide of the next one.
            self.dropped &= self.current != before;
            return;
        }
        if let (Some(loaded), Some(replay)) = (&mut self.loaded, &mut self.replay) {
            let before = loaded.game.study.len();
            match loaded.game.play(replay, self.current, movement) {
                Ok(id) => {
                    self.current = id;
                    self.selected_square = None;
                    self.promotion.clear();
                    if loaded.game.study.len() != before {
                        self.dirty = true;
                    }
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        }
    }

    fn start_play(&mut self, settings: PlaySettings) {
        if !self.leave(Leave::Play(settings)) {
            return;
        }
        // Drop any library game still loading so it cannot replace the new game.
        self.load_seq += 1;
        self.loading = false;
        let computer = format!("{} {}", settings.opponent(), settings.strength().to_lowercase());
        let mut game = Game::default();
        game.tags = vec![
            ("Event".into(), "Play vs computer".into()),
            ("White".into(), if settings.human == Color::White { "You".into() } else { computer.clone() }),
            ("Black".into(), if settings.human == Color::Black { "You".into() } else { computer }),
            ("Result".into(), "*".into()),
        ];
        // Play on from the position on the board; with no game open, from the start.
        let position = self.replay.as_ref().and_then(|r| r.nodes.get(self.current)?.position.clone());
        let stash = (self.loaded.take(), self.replay.take(), self.current);
        self.show_scratch(game, position.as_ref());
        self.flipped = settings.human == Color::Black;
        self.play = Some(Play { settings, job: None, error: None, stash, train: None, practice: None });
    }

    /// An unsaved board at the start position, shown whenever no game is open.
    /// Unknown tags stay empty so saving it asks for the game's details.
    fn show_analysis_board(&mut self, position: Option<&shakmaty::Chess>) {
        let mut game = Game::default();
        game.tags = vec![("Result".into(), "*".into())];
        self.show_scratch(game, position);
        self.flipped = position.is_some_and(|p| p.turn() == Color::Black);
    }

    /// Leaves the open game (asking about unsaved edits) for a fresh analysis board.
    fn new_board(&mut self) {
        if !self.leave(Leave::NewBoard) {
            return;
        }
        // Drop any library game still loading so it cannot replace the new board.
        self.load_seq += 1;
        self.loading = false;
        self.show_analysis_board(None);
    }

    /// Imports the analysis board as a new library game, then opens it.
    fn save_analysis(&mut self, ctx: &egui::Context) {
        let Some(loaded) = &self.loaded else { return };
        let pgn = match loaded.game.export_as_game(&loaded.notes) {
            Ok(pgn) => pgn,
            Err(e) => {
                self.error = Some(format!("Could not save the board: {e}"));
                return;
            }
        };
        let path = std::env::temp_dir().join("chesslib-board.pgn");
        match std::fs::write(&path, pgn) {
            Ok(()) => {
                self.import_files(vec![path], ctx);
                self.open_imported = self.importing;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Shows an unsaved game starting from `position` (the standard start when None).
    fn show_scratch(&mut self, mut game: Game, position: Option<&shakmaty::Chess>) {
        if let Some(position) = position {
            let fen = Fen::from_position(position, EnPassantMode::Legal).to_string();
            game.tags.extend([("SetUp".into(), "1".into()), ("FEN".into(), fen)]);
        }
        let mut notes = Default::default();
        game.move_comments_into(&mut notes);
        self.replay = game.replay().ok();
        self.folded.clear();
        self.loaded = Some(Loaded { id: -1, game, notes, starred: false });
        self.current = 0;
        self.dirty = false;
        // Scratch boards share an id, so replacing one must invalidate its old engine result.
        self.board_position = None;
        self.analysis_position = None;
        self.analysis = None;
        self.lines.clear();
        self.review_job = None;
        self.review_error = None;
        self.review_progress = (0, 0);
        self.slide = None;
    }

    fn edit_board(&mut self, ctx: &egui::Context) {
        let Some(editor) = &mut self.board_editor else { return };
        let (mut apply, mut cancel) = (None, false);
        let modal = egui::Modal::new(egui::Id::new("board-editor")).show(ctx, |ui| {
            ui.heading("Board editor");
            ui.label("Choose a piece, then click squares to place it. Right-click to remove.");
            ui.horizontal_top(|ui| {
                let cell = 46.0;
                let (board, _) = ui.allocate_exact_size(Vec2::splat(cell * 8.0 + 28.0), egui::Sense::hover());
                material(ui.painter(), &self.bookcloth, board, self.board_art.theme.frame(), 150.0);
                let origin = board.min + Vec2::splat(14.0);
                for row in 0..8 {
                    for col in 0..8 {
                        let (file, rank) = if self.flipped { (7 - col, row) } else { (col, 7 - row) };
                        let square = Square::new((rank * 8 + file) as u32);
                        let rect = egui::Rect::from_min_size(origin + Vec2::new(col as f32 * cell, row as f32 * cell), Vec2::splat(cell));
                        let piece = editor.setup.board.piece_at(square);
                        let label = piece.map(|p| format!("{square}: {:?} {:?}", p.color, p.role)).unwrap_or_else(|| format!("{square}: empty"));
                        let response = ui.interact(rect, ui.id().with(square), egui::Sense::click());
                        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
                        if response.clicked() { editor.place(square, editor.piece); }
                        if response.secondary_clicked() { editor.place(square, None); }
                        if col == 0 {
                            ui.painter().text(egui::pos2(board.left() + 7.0, rect.center().y), egui::Align2::CENTER_CENTER, (rank + 1).to_string(), egui::FontId::proportional(10.0), IVORY);
                        }
                        if row == 7 {
                            ui.painter().text(egui::pos2(rect.center().x, board.bottom() - 7.0), egui::Align2::CENTER_CENTER, ((b'a' + file as u8) as char).to_string(), egui::FontId::proportional(10.0), IVORY);
                        }
                    }
                }
                let squares = egui::Rect::from_min_size(origin, Vec2::splat(cell * 8.0));
                mini_board(ui.painter(), &self.board_art, squares, &editor.setup.board, self.flipped, None);
                ui.vertical(|ui| {
                    ui.set_width(280.0);
                    for color in [Color::White, Color::Black] {
                        ui.label(if color == Color::White { "White pieces" } else { "Black pieces" });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            for role in [Role::King, Role::Queen, Role::Rook, Role::Bishop, Role::Knight, Role::Pawn] {
                                let piece = Piece { color, role };
                                let label = format!("{color:?} {role:?}");
                                let image = egui::Image::new((self.board_art.pieces.id(), Vec2::splat(30.0))).uv(piece_uv(piece));
                                let response = ui.add(egui::Button::image(image).min_size(Vec2::splat(42.0)).selected(editor.piece == Some(piece)));
                                response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
                                if response.on_hover_text(label).clicked() { editor.piece = Some(piece); }
                            }
                        });
                    }
                    ui.selectable_value(&mut editor.piece, None, "Eraser");
                    ui.horizontal(|ui| {
                        if ui.button("Clear board").clicked() { editor.setup = Setup::empty(); }
                        if ui.button("Starting position").clicked() { editor.setup = Setup::initial(); }
                    });
                    ui.horizontal(|ui| {
                        ui.label("To move");
                        let before = editor.setup.turn;
                        ui.selectable_value(&mut editor.setup.turn, Color::White, "White");
                        ui.selectable_value(&mut editor.setup.turn, Color::Black, "Black");
                        if editor.setup.turn != before { editor.setup.ep_square = None; }
                    });
                    ui.label("Castling rights");
                    for (color, king, rooks) in [
                        (Color::White, Square::E1, [Square::H1, Square::A1]),
                        (Color::Black, Square::E8, [Square::H8, Square::A8]),
                    ] {
                        ui.horizontal(|ui| {
                            ui.label(format!("{color:?}"));
                            for (rook, label) in rooks.into_iter().zip(["O-O", "O-O-O"]) {
                                let available = editor.setup.board.piece_at(king) == Some(color.king()) && editor.setup.board.piece_at(rook) == Some(color.rook());
                                let mut enabled = editor.setup.castling_rights.contains(rook);
                                if ui.add_enabled(available, egui::Checkbox::new(&mut enabled, label)).changed() {
                                    editor.setup.castling_rights.set(rook, enabled);
                                }
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label("En passant");
                        egui::ComboBox::from_id_salt("editor-ep")
                            .selected_text(editor.setup.ep_square.map(|s| s.to_string()).unwrap_or_else(|| "None".into()))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut editor.setup.ep_square, None, "None");
                                let rank = if editor.setup.turn == Color::White { 5 } else { 2 };
                                for file in 0..8 {
                                    let square = Square::new(rank * 8 + file);
                                    ui.selectable_value(&mut editor.setup.ep_square, Some(square), square.to_string());
                                }
                            });
                    });
                    ui.horizontal(|ui| {
                        ui.label("Move number");
                        let mut number = editor.setup.fullmoves.get();
                        if ui.add(egui::DragValue::new(&mut number).range(1..=u32::MAX)).changed() {
                            editor.setup.fullmoves = std::num::NonZeroU32::new(number).unwrap();
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Halfmove clock");
                        ui.add(egui::DragValue::new(&mut editor.setup.halfmoves).range(0..=u32::MAX));
                    });
                });
            });
            ui.set_width(690.0);
            let position = editor.setup.clone().position::<shakmaty::Chess>(shakmaty::CastlingMode::Standard);
            if let Err(error) = &position {
                ui.colored_label(RIBBON, format!("Invalid position: {error}."));
            } else {
                ui.label("Position is valid.");
            }
            ui.small("Apply starts a new line from this position, replacing this unsaved board's moves and notes.");
            ui.horizontal(|ui| {
                if ui.add_enabled(position.is_ok(), egui::Button::new("Apply position")).clicked() { apply = position.ok(); }
                cancel = ui.button("Cancel").clicked();
            });
        });
        if let Some(position) = apply {
            let flipped = self.flipped;
            self.show_analysis_board(Some(&position));
            self.flipped = flipped;
            self.dirty = false;
            self.board_editor = None;
            self.position_changed();
        } else if cancel || modal.should_close() {
            self.board_editor = None;
        }
    }

    /// Puzzles from one game (both sides), or from every reviewed game for the remembered player.
    fn start_training(&mut self, game: Option<i64>) {
        let player = if game.is_some() { "" } else { self.train_player.as_str() };
        let puzzles = match library::mistakes(&self.db, game, player) {
            Ok(puzzles) => puzzles,
            Err(e) => {
                self.error = Some(format!("Could not collect mistakes: {e}"));
                return;
            }
        };
        if puzzles.is_empty() {
            self.error = Some(if game.is_some() {
                "This game has no blunders, or it hasn't been reviewed yet. Open it and run Analyze whole game first.".into()
            } else {
                "No blunders found. Run Analyze whole game on some games first, or check the player name.".into()
            });
            return;
        }
        if !self.leave(Leave::Train(game)) {
            return;
        }
        self.load_seq += 1;
        self.loading = false;
        let stash = (self.loaded.take(), self.replay.take(), self.current);
        let settings = PlaySettings { human: Color::White, level: 0, maia: false, rating: 1500, show_evaluation: false };
        self.play = Some(Play { settings, job: None, error: None, stash, train: Some(Train { puzzles, index: 0, revealed: false }), practice: None });
        self.show_puzzle(0);
    }

    fn show_puzzle(&mut self, index: usize) {
        let Some(play) = &mut self.play else { return };
        let Some(train) = &mut play.train else { return };
        train.index = index;
        train.revealed = false;
        let puzzle = &train.puzzles[index];
        let mut game = Game::default();
        game.tags = vec![
            ("Event".into(), "Train on mistakes".into()),
            ("White".into(), puzzle.white.clone()),
            ("Black".into(), puzzle.black.clone()),
            ("Result".into(), "*".into()),
        ];
        let position = puzzle.position.clone();
        play.settings.human = position.turn();
        self.flipped = position.turn() == Color::Black;
        self.show_scratch(game, Some(&position));
    }

    fn train_panel(&mut self, ui: &mut egui::Ui) {
        let (Some(play), Some(replay)) = (&mut self.play, &self.replay) else { return };
        let Some(train) = &mut play.train else { return };
        let (index, total) = (train.index, train.puzzles.len());
        let puzzle = &train.puzzles[index];
        section(ui, "Train on mistakes", &format!("Puzzle {} of {total}", index + 1));
        ui.label(format!("{} — {} · {}", puzzle.white, puzzle.black, puzzle.date));
        let side = if puzzle.position.turn() == Color::White { "White" } else { "Black" };
        ui.label(format!("{side} to move. The game went {} here, a blunder. Find a better move.", puzzle.played));
        ui.add_space(6.0);
        let parse = |san: &str| san.parse::<shakmaty::san::SanPlus>().ok()?.san.to_move(&puzzle.position).ok();
        let best = puzzle.best.split_whitespace().next().and_then(parse);
        // The board locks after one move, so the board shows either the puzzle or one reply to it.
        if self.current == 0 {
            ui.label(RichText::new("Your move").strong());
        } else {
            let san = &replay.nodes[self.current].san;
            let tried = parse(san);
            if tried.is_some() && tried == best {
                ui.label(RichText::new(format!("Correct — {san} is the engine's move.")).strong());
            } else if tried.is_some() && tried == parse(&puzzle.played) {
                ui.label("That's the move from the game. Try again.");
            } else {
                ui.label(format!("{san} isn't the engine's choice. Try again or show the answer."));
            }
        }
        let mut revealed = train.revealed;
        if revealed {
            let line: Vec<_> = puzzle.best.split_whitespace().take(4).collect();
            ui.label(format!("Engine line: {} …", line.join(" ")));
        }
        let (mut retry, mut next) = (false, false);
        ui.horizontal_wrapped(|ui| {
            retry = keyed(ui.add_enabled(self.current != 0, egui::Button::new("Try again")), CMD, egui::Key::T, "");
            revealed |= keyed(ui.add_enabled(!revealed, egui::Button::new("Show answer")), CMD, egui::Key::I, "");
            next = keyed(ui.button(if index + 1 < total { "Next puzzle" } else { "Finish" }), CMD, egui::Key::CloseBracket, "");
        });
        train.revealed = revealed;
        ui.small("Moves are checked against the review's best move; another strong move may also hold.");
        if retry {
            self.current = 0;
        }
        if next {
            if index + 1 < total {
                self.show_puzzle(index + 1);
            } else {
                self.leave_play();
            }
        }
    }

    fn leave_play(&mut self) {
        if let Some(play) = self.play.take() {
            (self.loaded, self.replay, self.current) = play.stash;
            // Practice keeps the open game's moves as its book.
            if let Some(practice) = play.practice {
                self.replay = Some(practice.book);
            }
            self.flipped = self.loaded.as_ref().is_some_and(|l| l.game.flipped);
            self.dirty = false;
        }
    }

    /// 1…9 go on with the move of the board's branch arrow with that number.
    fn follow_branch_key(&mut self, ctx: &egui::Context) {
        let Some(replay) = &self.replay else { return };
        let children = &replay.nodes[self.current].children;
        if self.play.is_some() || children.len() < 2 {
            return;
        }
        let pressed = BRANCH_KEYS.iter().position(|&key| ctx.input(|i| i.modifiers.is_none() && i.key_pressed(key)));
        if let Some(&child) = pressed.and_then(|n| children.get(n))
            && replay.nodes[child].position.is_some()
        {
            self.current = child;
        }
    }

    /// The line tree: every line of the open game as a column, each move a node at its ply, beside a
    /// board that shows the hovered move. Clicking a move zooms in so it becomes the top; clicking the top
    /// zooms out a move. Right-clicking offers to go to the move or delete it.
    fn line_tree(&mut self, ctx: &egui::Context) {
        const COLUMN: f32 = 78.0;
        const ROW: f32 = 28.0;
        let Some(scrolled) = self.line_tree else { return };
        let Some(replay) = &self.replay else {
            self.line_tree = None;
            return;
        };
        // The zoomed-in move is kept as its moves from the start, which survive the renumbering a delete
        // brings; if it is gone the tree shows the deepest move still there.
        let (root_id, last_id, glide_id) = (egui::Id::new("line-tree-root"), egui::Id::new("line-tree-last"), egui::Id::new("line-tree-glide"));
        let mut root = 0;
        for san in ctx.data(|d| d.get_temp::<Vec<String>>(root_id)).unwrap_or_default() {
            let Some(&child) = replay.nodes[root].children.iter().find(|&&c| replay.nodes[c].san == san) else { break };
            root = child;
        }
        let columns = tree_columns(replay, root);
        let in_tree: Vec<usize> = (0..replay.nodes.len()).filter(|&n| columns[n].is_some()).collect();
        let column_count = columns.iter().flatten().max().map_or(1, |c| c + 1);
        let top = replay.nodes[root].ply;
        let plies = in_tree.iter().map(|&n| replay.nodes[n].ply - top).max().unwrap_or(0) + 1;
        let lines = in_tree.iter().filter(|&&n| n > 0 && replay.nodes[n].children.is_empty()).count();
        let screen = ctx.content_rect();
        let size = Vec2::new((screen.width() - 96.0).clamp(480.0, 1500.0), (screen.height() - 150.0).clamp(280.0, 900.0));
        let side = (size.x * 0.3).clamp(200.0, 340.0);
        let (mut hovered, mut chosen, mut zoom, mut delete, mut close) = (None, None, None, None, false);
        // The last hovered move stays on the preview board, so moving between moves never flashes the current one.
        let last = ctx.data(|d| d.get_temp::<usize>(last_id)).filter(|&n| n < replay.nodes.len());
        let modal = egui::Modal::new(egui::Id::new("line-tree")).show(ctx, |ui| {
            ui.set_width(size.x);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Line tree").font(desk_bold(19.0)));
                let plural = if lines == 1 { "" } else { "s" };
                let from = if root > 0 { format!(" from {}", move_label(replay, root, true)) } else { String::new() };
                let hint = format!("{lines} line{plural}{from} · click a move to zoom in, the top one to zoom out · right-click to go there or delete");
                ui.label(RichText::new(hint).size(12.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button("Done").clicked();
                    if root > 0 && ui.button("Whole tree").clicked() {
                        zoom = Some(0);
                    }
                });
            });
            ui.horizontal_top(|ui| {
                ui.allocate_ui(Vec2::new(size.x - side - 16.0, size.y), |ui| {
                    egui::ScrollArea::both().id_salt("line-tree").auto_shrink(false).show_viewport(ui, |ui, viewport| {
                        let origin = ui.max_rect().min;
                        ui.allocate_rect(egui::Rect::from_min_size(origin, Vec2::new(column_count as f32 * COLUMN + 8.0, plies as f32 * ROW + 8.0)), egui::Sense::hover());
                        let node_rect = |node: usize| egui::Rect::from_min_size(
                            origin + Vec2::new(columns[node].unwrap_or(0) as f32 * COLUMN + 4.0, (replay.nodes[node].ply - top) as f32 * ROW + 4.0),
                            Vec2::new(COLUMN - 12.0, ROW - 8.0),
                        );
                        // On opening, show the current move; after a zoom, the new top.
                        if !scrolled {
                            ui.scroll_to_rect(node_rect(if root == 0 { self.current } else { root }), Some(egui::Align::Center));
                        }
                        let visible = viewport.translate(origin.to_vec2()).expand(COLUMN);
                        // A move is numbered when it is White's, opens its column, or is the game's first.
                        let label = |node: usize| match replay.nodes[node].parent {
                            None => "Start".to_owned(),
                            Some(parent) => move_label(replay, node, columns[node] != columns[parent] || parent == 0),
                        };
                        let shown: Vec<usize> = in_tree.iter().copied().filter(|&n| visible.intersects(node_rect(n))).collect();
                        for &node in &shown {
                            let response = ui.interact(node_rect(node), egui::Id::new(("line-tree-node", node)), egui::Sense::click());
                            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label(node)));
                            if response.hovered() {
                                hovered = Some(node);
                            }
                            if response.clicked() {
                                zoom = if node == root { replay.nodes[root].parent } else { Some(node) };
                            }
                            let menu = response.context_menu(|ui| {
                                if ui.button("Go to this move").clicked() {
                                    chosen = Some(node);
                                    ui.close();
                                }
                                if node > 0 && ui.button("Delete from here").on_hover_text("Remove this move and everything after it, with their notes").clicked() {
                                    delete = Some(node);
                                    ui.close();
                                }
                            });
                            // Keep showing the right-clicked move while its menu is open.
                            if menu.is_some() && hovered.is_none() {
                                hovered = Some(node);
                            }
                        }
                        // The way from the start to the shown move is drawn in green.
                        let path: HashSet<usize> = moves_to(replay, hovered.or(last).unwrap_or(self.current)).into_iter().chain([0]).collect();
                        let painter = ui.painter();
                        let rule = egui::Stroke::new(1.2_f32, Color32::from_rgb(201, 184, 160));
                        let way = egui::Stroke::new(2.4_f32, GREEN);
                        for &node in &in_tree {
                            let rect = node_rect(node);
                            // Side lines leave along a rail just under their parent, then drop into their column.
                            let rail = rect.bottom() + 4.0;
                            for (i, &child) in replay.nodes[node].children.iter().enumerate() {
                                let to = node_rect(child).center_top();
                                let stroke = if path.contains(&child) { way } else { rule };
                                let points = if i == 0 { vec![rect.center_bottom(), to] } else { vec![egui::pos2(rect.center().x, rail), egui::pos2(to.x, rail), to] };
                                if visible.intersects(egui::Rect::from_points(&points)) {
                                    painter.add(egui::Shape::line(points, stroke));
                                }
                            }
                        }
                        for node in shown {
                            let rect = node_rect(node);
                            let (fill, stroke) = if node == self.current {
                                (LIBRARY_SELECTION, egui::Stroke::new(1.5_f32, GREEN))
                            } else if Some(node) == hovered {
                                (Color32::from_rgb(244, 232, 220), egui::Stroke::new(1.5_f32, PRACTICE_BRONZE))
                            } else {
                                (Color32::from_rgb(251, 246, 239), if path.contains(&node) { egui::Stroke::new(1.2_f32, GREEN) } else { rule })
                            };
                            painter.rect(rect, 5, fill, stroke, egui::StrokeKind::Inside);
                            let font = |size| if columns[node] == Some(0) { desk_bold(size) } else { egui::FontId::proportional(size) };
                            let label = label(node);
                            let mut galley = painter.layout_no_wrap(label.clone(), font(12.0), INK);
                            // A long move like "12…Qxf7+" takes a smaller size to stay inside its box.
                            if galley.size().x > rect.width() - 4.0 {
                                galley = painter.layout_no_wrap(label, font(10.0), INK);
                            }
                            painter.galley(rect.center() - galley.size() * 0.5, galley, INK);
                        }
                    });
                });
                ui.vertical(|ui| {
                    ui.set_width(side);
                    let focus = hovered.or(last).unwrap_or(self.current);
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(side), egui::Sense::hover());
                    if let Some(position) = &replay.nodes[focus].position {
                        // The preview glides from the board it showed before, as the main board does.
                        let board = position.board();
                        let stored = ui.data(|d| d.get_temp::<(shakmaty::Board, shakmaty::Board, Instant)>(glide_id));
                        let (shown, mut before, mut started) = stored.unwrap_or_else(|| (board.clone(), board.clone(), Instant::now()));
                        if shown != *board {
                            (before, started) = (shown, Instant::now());
                        }
                        let t = started.elapsed().as_secs_f32() / SLIDE;
                        if t < 1.0 {
                            ui.ctx().request_repaint();
                        }
                        mini_board(ui.painter(), &self.board_art, rect, board, self.flipped, (t < 1.0).then_some((&before, t)));
                        ui.data_mut(|d| d.insert_temp(glide_id, (board.clone(), before, started)));
                        if let Some(movement) = practice::book_move(replay, focus) {
                            let cell = side / 8.0;
                            let center = |square: Square| {
                                let (file, rank) = (u32::from(square.file()) as f32, u32::from(square.rank()) as f32);
                                let (col, row) = if self.flipped { (7.0 - file, rank) } else { (file, 7.0 - rank) };
                                rect.min + Vec2::new((col + 0.5) * cell, (row + 0.5) * cell)
                            };
                            let color = Color32::from_rgba_unmultiplied(120, 80, 40, 190);
                            paint_arrow(ui.painter(), center(movement.from().unwrap_or(movement.to())), center(move_destination(movement)), color, cell * 0.36, cell * 0.13, cell * 0.2);
                        }
                    }
                    ui.add_space(6.0);
                    let text = moves_to(replay, focus).iter().enumerate().map(|(i, &n)| move_label(replay, n, i == 0)).collect::<Vec<_>>().join(" ");
                    ui.add(egui::Label::new(RichText::new(if text.is_empty() { "Starting position".into() } else { text }).size(12.5)).wrap());
                    if let Some(note) = self.loaded.as_ref().and_then(|l| l.notes.get(&focus)).map(|n| n.trim()).filter(|n| !n.is_empty()) {
                        ui.add(egui::Label::new(RichText::new(note).size(12.5).color(MUTED)).wrap());
                    }
                });
            });
        });
        if let Some(node) = zoom {
            let sans: Vec<String> = moves_to(replay, node).into_iter().map(|n| replay.nodes[n].san.clone()).collect();
            ctx.data_mut(|d| d.insert_temp(root_id, sans));
        }
        match (hovered, delete) {
            // Node numbers change once the move is deleted.
            (_, Some(_)) => ctx.data_mut(|d| d.remove::<usize>(last_id)),
            (Some(node), None) => ctx.data_mut(|d| d.insert_temp(last_id, node)),
            (None, None) => {}
        }
        if let Some(node) = chosen {
            self.current = node;
            self.line_tree = None;
        } else if let Some(node) = delete {
            // The usual "Delete from here" confirmation opens on top; the tree stays to show the result.
            self.delete_from = Some(node);
            self.line_tree = Some(true);
        } else if close || modal.should_close() {
            self.line_tree = None;
        } else {
            // A zoom scrolls to the new top on the next frame.
            self.line_tree = Some(scrolled && zoom.is_none());
        }
        // The next opening starts from the whole tree and the current move.
        if self.line_tree.is_none() {
            ctx.data_mut(|d| {
                d.remove::<Vec<String>>(root_id);
                d.remove::<usize>(last_id);
                d.remove::<(shakmaty::Board, shakmaty::Board, Instant)>(glide_id);
            });
        }
    }

    fn practising(&self) -> bool {
        self.play.as_ref().is_some_and(|p| p.practice.is_some())
    }

    /// The side Move practice is for: the one at the bottom of the board.
    fn practice_color(&self) -> Color {
        if self.flipped { Color::Black } else { Color::White }
    }

    fn open_practice_setup(&mut self) {
        match library::students(&self.db) {
            Ok(students) => {
                let saved = NSUserDefaults::standardUserDefaults().integerForKey(ns_string!("PracticeStudent")) as i64;
                let student = students.iter().map(|s| s.0).find(|&id| id == saved).or(students.first().map(|s| s.0));
                self.practice_setup = Some(PracticeSetup { students, student, name: String::new(), most_missed: false, summary: None, erase: false });
            }
            Err(e) => self.error = Some(format!("Could not read the students: {e}")),
        }
    }

    /// How the student stands on the open game's lines for the practice colour.
    fn practice_summary(&self, student: i64) -> String {
        let Some(replay) = &self.replay else { return String::new() };
        let color = self.practice_color();
        let cards = practice::cards(replay, color);
        let lines = practice::lines(replay, &cards);
        if lines.is_empty() {
            return format!("This game has no {} moves to practise.", if color == Color::White { "White" } else { "Black" });
        }
        let record = match library::practice_record(&self.db, student) {
            Ok(record) => record,
            Err(e) => return format!("Could not read the student's record: {e}"),
        };
        let (all, new, due, missed) = practice::tally(&cards, &record, practice::now());
        let with_misses = lines.iter().filter(|l| practice::misses(l, &cards, &record) > 0).count();
        format!("{} lines · {with_misses} with a missed move · {all} moves to know\n{new} never tried · {due} due for review · {missed} of them missed before", lines.len())
    }

    /// Practises the open game's lines from its start for the side at the bottom of the board: all
    /// of them, or with `most_missed` those where the student missed a move.
    fn start_practice(&mut self, student: i64, most_missed: bool) {
        if !self.leave(Leave::Practice(student, most_missed)) {
            return;
        }
        let (record, name) = match library::practice_record(&self.db, student).and_then(|r| Ok((r, library::students(&self.db)?))) {
            Ok((record, students)) => (record, students.into_iter().find(|s| s.0 == student).map(|s| s.1).unwrap_or_default()),
            Err(e) => {
                self.error = Some(format!("Could not read the student's record: {e}"));
                return;
            }
        };
        let color = self.practice_color();
        let Some(book) = self.replay.take() else { return };
        let notes = self.loaded.as_ref().map(|l| l.notes.clone()).unwrap_or_default();
        let random = NSUserDefaults::standardUserDefaults().boolForKey(ns_string!("PracticeRandom"));
        let practice = Practice::new((student, name.clone()), color, book, notes, record, most_missed, random);
        if practice.todo.is_empty() {
            let side = if color == Color::White { "White" } else { "Black" };
            self.error = Some(if practice.lines.is_empty() {
                format!("This game has no {side} moves to practise. Flip the board to practise the other side.")
            } else {
                format!("{name} hasn't missed any {side} moves in this game yet. Practise all lines first.")
            });
            self.replay = Some(practice.book);
            return;
        }
        // Drop any library game still loading so it cannot replace the practice board.
        self.load_seq += 1;
        self.loading = false;
        let stash = (self.loaded.take(), None, self.current);
        let mut game = Game::default();
        game.tags = vec![
            ("Event".into(), "Move practice".into()),
            ("White".into(), if color == Color::White { name.clone() } else { "Book".into() }),
            ("Black".into(), if color == Color::Black { name } else { "Book".into() }),
            ("Result".into(), "*".into()),
        ];
        self.show_scratch(game, practice.book.nodes[0].position.as_ref());
        self.flipped = color == Color::Black;
        let settings = PlaySettings { human: color, level: 0, maia: false, rating: 1500, show_evaluation: false };
        self.play = Some(Play { settings, job: None, error: None, stash, train: None, practice: Some(practice) });
    }

    /// Runs `f` on the practice with its scratch board, showing any error.
    fn with_practice(&mut self, f: impl FnOnce(&mut Practice, &rusqlite::Connection, &mut Game, &mut Replay, &mut usize) -> anyhow::Result<()>) {
        let (Some(play), Some(loaded), Some(replay)) = (&mut self.play, &mut self.loaded, &mut self.replay) else { return };
        let Some(practice) = &mut play.practice else { return };
        if let Err(e) = f(practice, &self.db, &mut loaded.game, replay, &mut self.current) {
            self.error = Some(format!("Move practice: {e}"));
        }
        if let Some(name) = practice.sound.take()
            && self.sounds_enabled
            && let Some(sound) = NSSound::soundNamed(&NSString::from_str(name))
        {
            sound.stop();
            sound.play();
        }
    }

    fn practice_panel(&mut self, ui: &mut egui::Ui) {
        self.with_practice(|p, _, game, board, at| p.step(game, board, at, Instant::now()));
        let Some(p) = self.play.as_ref().and_then(|p| p.practice.as_ref()) else {
            return;
        };
        let side = if p.color == Color::White {
            "White"
        } else {
            "Black"
        };
        let (remaining, total) = (p.todo.len(), p.lines.len());
        let your_turn = p.your_turn();
        let has_hint = p.hint().is_some();
        let status = if remaining == 0 {
            "All lines done"
        } else if p.rewinding {
            "Going back for the next line…"
        } else if p.expected().is_none() {
            "Line complete"
        } else if has_hint {
            "New move: follow the arrow"
        } else if your_turn {
            "Your move"
        } else {
            "Opponent's move…"
        };
        if !your_turn && remaining != 0 {
            ui.ctx()
                .request_repaint_after(p.wait.saturating_duration_since(Instant::now()));
        }
        let (lines, found, missed) = p.score;
        let (all, new, due, fix) = practice::tally(&p.cards, &p.record, practice::now());
        ui.add_space(6.0);
        let mut shuffle = false;
        let show = notebook_card()
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                practice_header(ui, &self.board_art.pieces, &p.student.1);
                ui.horizontal(|ui| {
                    PracticeIcon::Target.show(ui, 18.0, MUTED);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let toggle = ui.selectable_label(p.random, "Random");
                        shuffle = keyed(toggle, egui::Modifiers::NONE, egui::Key::R, "Pick each next line at random instead of by schedule");
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(format!("Playing {side} · {remaining} of {total} lines to go")).wrap());
                        });
                    });
                });
                practice_progress(ui, remaining, total);
                ui.add_space(3.0);
                let show = practice_action(ui, status, remaining != 0 && your_turn && !has_hint);
                if !p.feedback.is_empty() {
                    ui.colored_label(if p.missed { RIBBON } else { INK }, &p.feedback);
                }
                let session = |ui: &mut egui::Ui| practice_stat(
                    ui, PracticeIcon::Layers, "This session",
                    format!("{lines} lines · {found} moves"), format!("{missed} missed"),
                );
                let game = |ui: &mut egui::Ui| practice_stat(
                    ui, PracticeIcon::Gamepad, "This game",
                    format!("{all} moves"), format!("{new} never tried · {due} due · {fix} missed before"),
                );
                ui.add_space(2.0);
                if ui.available_width() >= 230.0 {
                    ui.columns_const(|[left, right]| {
                        let (mut session, mut game) = (session(left), game(right));
                        let bottom = session.content_ui.min_rect().bottom().max(game.content_ui.min_rect().bottom());
                        session.content_ui.expand_to_include_y(bottom);
                        game.content_ui.expand_to_include_y(bottom);
                        session.end(left);
                        game.end(right);
                    });
                } else {
                    session(ui).end(ui);
                    game(ui).end(ui);
                }
                if let Some(note) = p.notes.get(&p.book_at).map(|n| n.trim()).filter(|n| !n.is_empty()) {
                    egui::Frame::new().fill(Color32::from_rgb(242, 233, 227))
                        .corner_radius(10).inner_margin(10).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_top(|ui| {
                                PracticeIcon::Note.show(ui, 18.0, MUTED);
                                ui.add(egui::Label::new(RichText::new(note).size(13.0)).wrap());
                            });
                        });
                }
                show
            }).inner;
        if show {
            self.with_practice(|p, db, game, board, at| {
                p.show_move(db, game, board, at, Instant::now())
            });
        }
        if shuffle && let Some(p) = self.play.as_mut().and_then(|p| p.practice.as_mut()) {
            p.random = !p.random;
            NSUserDefaults::standardUserDefaults().setBool_forKey(p.random, ns_string!("PracticeRandom"));
        }
    }

    /// Flips the board and remembers it with the game.
    fn flip(&mut self) {
        self.flipped = !self.flipped;
        let flipped = self.flipped;
        self.save_meta(move |l| l.game.flipped = flipped);
    }

    fn play_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.position_changed();
        self.poll_analysis();
        if self.play.as_ref().is_some_and(|p| p.train.is_some()) {
            return self.train_panel(ui);
        }
        if self.practising() {
            return self.practice_panel(ui);
        }
        let (Some(play), Some(loaded), Some(replay)) = (&mut self.play, &mut self.loaded, &mut self.replay) else { return };
        let mut moved = None;
        if let Some((node, job)) = &play.job {
            while let Ok(event) = job.receive.try_recv() {
                if let engine::Event::Moved(result) = event {
                    moved = Some((*node, result));
                }
            }
        }
        if let Some((node, result)) = moved {
            play.job = None;
            match result.and_then(|movement| loaded.game.play(replay, node, movement)) {
                // The reply lands even if the player stepped back; the board follows only from the tip.
                Ok(id) if self.current == node => self.current = id,
                Ok(_) => {}
                Err(e) => play.error = Some(e.to_string()),
            }
        }
        let human = play.settings.human;
        // The computer already answered here (a step forward, or the player repeated a move), so go on to its answer.
        if replay.nodes[self.current].position.as_ref().is_some_and(|p| p.turn() != human)
            && let Some(next) = replay.next(self.current)
        {
            self.current = next;
        }
        let opponent = play.settings.opponent();
        section(ui, format!("Play vs {opponent}"), &play.settings.strength());
        let Some(position) = replay.nodes[self.current].position.clone() else { return };
        let over = position.outcome().known();
        if let Some(path) = if play.settings.maia { &self.lc0 } else { &self.engine_path }
            && over.is_none()
            && position.turn() != human
            && replay.nodes[self.current].children.is_empty()
            && play.job.is_none()
            && play.error.is_none()
        {
            let maia = play.settings.maia.then_some(play.settings.rating);
            play.job = Some((self.current, engine::start_move(path.clone(), position.clone(), play.settings.level, maia, ctx.clone())));
        }
        if let Some(path) = &self.engine_path
            && play.settings.show_evaluation
            && over.is_none()
            && self.analysis.is_none()
            && self.analysis_error.is_none()
        {
            self.analysis = Some(engine::start(path.clone(), position.clone(), engine::Go::Infinite, 1, ctx.clone()));
        }
        if let Some(outcome) = over {
            ui.label(RichText::new(match outcome.winner() {
                Some(winner) if winner == human => "Checkmate — you win".to_string(),
                Some(_) => format!("Checkmate — {opponent} wins"),
                None => "Draw".to_string(),
            }).strong());
        } else if play.job.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("{opponent} is thinking…"));
            });
        } else if position.turn() == human {
            ui.label(RichText::new("Your move").strong());
        } else if play.error.is_none() {
            ui.label(format!("{opponent} to move."));
        }
        if let Some(error) = play.error.clone() {
            ui.colored_label(Color32::DARK_RED, error);
            if keyed(ui.button("Try again"), CMD, egui::Key::T, "") {
                play.error = None;
            }
        }
        if let Some(error) = &self.analysis_error {
            ui.colored_label(Color32::DARK_RED, error);
        }
        ui.small("Step back and play a different move to take one back.");
    }

    fn position_changed(&mut self) {
        let key = self.loaded.as_ref().map(|g| (g.id, self.current));
        let game = self.loaded.as_ref().map(|g| g.id);
        if self.review_game != game {
            self.review_job = None;
            self.review_error = None;
            self.review_progress = (0, 0);
            self.review_game = game;
        }
        if key != self.board_position {
            if self.sounds_enabled
                && let (Some((game, current)), Some((previous_game, previous)), Some(replay)) =
                    (key, self.board_position, &self.replay)
                && game == previous_game
                && let Some(cue) = move_sound(replay, previous, current)
                && let Some(sound) = match cue {
                    BoardSound::Placement => &self.placement_sound,
                    BoardSound::Capture => &self.capture_sound,
                    BoardSound::Slide => &self.slide_sound,
                }
            {
                if sound.isPlaying() {
                    sound.stop();
                }
                sound.play();
            }
            self.selected_square = None;
            self.promotion.clear();
            let dropped = std::mem::take(&mut self.dropped);
            self.slide = match (key, self.board_position) {
                (Some((game, _)), Some((previous_game, previous))) if game == previous_game && !dropped => Some((previous, Instant::now())),
                _ => None,
            };
            self.board_position = key;
        }
        if key != self.analysis_position {
            self.analysis = None;
            self.lines.clear();
            self.analysis_error = None;
            self.analysis_done = false;
            self.analysis_position = key;
        }
    }

    fn poll_analysis(&mut self) {
        let mut finished = None;
        if let Some(job) = &self.analysis {
            while let Ok(event) = job.receive.try_recv() {
                match event {
                    engine::Event::Update(e) => {
                        self.lines.retain(|l| l.multipv != e.multipv);
                        self.lines.push(e);
                        self.lines.sort_by_key(|l| l.multipv);
                    }
                    engine::Event::Finished(result) => finished = Some(result),
                    _ => {}
                }
            }
        }
        if let Some(result) = finished {
            self.analysis = None;
            self.analysis_done = true;
            if let Err(e) = result {
                self.analysis_error = Some(e.to_string());
                self.continuous = false;
            }
        }
    }

    fn poll_study_engine(&mut self) {
        self.position_changed();
        self.poll_analysis();
        let mut reviewed = None;
        if let Some(job) = &self.review_job {
            while let Ok(event) = job.receive.try_recv() {
                match event {
                    engine::Event::Progress { done, total } => self.review_progress = (done, total),
                    engine::Event::Reviewed(result) => reviewed = Some(result),
                    _ => {}
                }
            }
        }
        if let Some(result) = reviewed {
            self.review_job = None;
            match result {
                Ok(report) => {
                    if let Some(loaded) = &mut self.loaded {
                        loaded.game.review = Some(report);
                        // With edits pending, the review belongs to the edited moves and saves with them.
                        if !self.dirty {
                            self.dirty = true;
                            self.save();
                        }
                    }
                }
                Err(e) => self.review_error = Some(e.to_string()),
            }
        }
    }

    /// Keeps analysis and game review running while the Stockfish panel is off screen.
    fn background_engine(&mut self, ctx: &egui::Context) {
        self.poll_study_engine();
        let position = self.replay.as_ref().and_then(|r| r.nodes[self.current].position.clone());
        self.start_continuous_analysis(ctx, position);
    }

    fn start_continuous_analysis(
        &mut self,
        ctx: &egui::Context,
        position: Option<shakmaty::Chess>,
    ) {
        if self.continuous
            && !self.loading
            && self.analysis.is_none()
            && !self.analysis_done
            && self.review_job.is_none()
            && let (Some(path), Some(position)) = (&self.engine_path, position)
            && !position.outcome().is_known()
        {
            self.analysis = Some(engine::start(
                path.clone(),
                position,
                if self.engine_max_depth > 0 { engine::Go::Depth(self.engine_max_depth) } else { engine::Go::Infinite },
                self.engine_lines,
                ctx.clone(),
            ));
        }
    }

    fn engine_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.poll_study_engine();
        let position = self
            .replay
            .as_ref()
            .and_then(|r| r.nodes[self.current].position.clone());
        let terminal = position.as_ref().is_some_and(|p| p.outcome().is_known());
        let available =
            position.is_some() && !terminal && !self.loading && self.engine_path.is_some();
        ui.add_space(6.0);
        ui.separator();
        ui.horizontal(|ui| {
            let (mark, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
            ui.painter().circle_filled(mark.center(), 7.0, GREEN);
            ui.painter().text(mark.center(), egui::Align2::CENTER_CENTER, "S", desk_bold(9.0), LIBRARY_FIELD);
            ui.label(RichText::new("Stockfish").font(desk_bold(14.0)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let before = self.engine_lines;
                let menu = ui.menu_button(format!("{} {} ⌄", before, if before == 1 { "line" } else { "lines" }), |ui| {
                    for n in 1..=5 {
                        if ui.selectable_value(&mut self.engine_lines, n, format!("{n} {}", if n == 1 { "line" } else { "lines" })).clicked() {
                            ui.close();
                        }
                    }
                    ui.separator();
                    if ui.button("Stockfish settings…").clicked() {
                        self.engine_settings_open = true;
                        ui.close();
                    }
                });
                if shortcut_pressed(&menu.response, &egui::KeyboardShortcut::new(CMD, egui::Key::Comma)) {
                    self.engine_settings_open = true;
                }
                if before != self.engine_lines {
                    self.apply_engine_line_count();
                }
            });
        });
        ui.horizontal(|ui| {
            let continuous = ui.scope(|ui| {
                let widgets = &mut ui.visuals_mut().widgets;
                for state in [&mut widgets.inactive, &mut widgets.hovered, &mut widgets.active] {
                    state.corner_radius = egui::CornerRadius::same(2);
                    if self.continuous {
                        state.bg_fill = GREEN;
                        state.fg_stroke = egui::Stroke::new(1.8_f32, LIBRARY_FIELD);
                    }
                }
                let label = RichText::new("Continuous").size(12.5).color(INK);
                ui.add_enabled(self.engine_path.is_some(), egui::Checkbox::new(&mut self.continuous, label))
            }).inner;
            if continuous.on_hover_text("Continuous analysis · L").changed()
            {
                self.analysis = None;
                self.lines.clear();
                self.analysis_error = None;
                self.analysis_done = false;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if keyed(
                    ui.add_enabled(available && self.review_job.is_none(), egui::Button::new("Analyze 3 s")),
                    egui::Modifiers::NONE,
                    egui::Key::A,
                    "Analyze this position once for three seconds",
                ) {
                    self.continuous = false;
                    drop(self.analysis.take());
                    self.lines.clear();
                    self.analysis_error = None;
                    self.analysis = Some(engine::start(
                        self.engine_path.clone().unwrap(),
                        position.clone().unwrap(),
                        engine::Go::Time(3000),
                        self.engine_lines,
                        ctx.clone(),
                    ));
                }
            });
        });
        if !self.lines.is_empty() || self.analysis.is_some() {
            ui.horizontal(|ui| {
                if let Some(line) = self.lines.first() {
                    let max = self.continuous && self.analysis_done && self.engine_max_depth > 0;
                    ui.small(format!("Depth {}{}", line.depth, if max { " · max reached" } else { "" }));
                }
                if let Some(best) = self.lines.first().and_then(|e| e.best)
                    && ui
                        .add_enabled(!self.loading, egui::Button::new("Play best"))
                        .on_hover_text("Space")
                        .clicked()
                {
                    self.play(best);
                }
                if self.analysis.is_some() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if keyed(ui.button("Stop"), CMD, egui::Key::Period, "") {
                            self.continuous = false;
                            self.analysis = None;
                            self.lines.clear();
                        }
                        ui.spinner();
                    });
                }
            });
        }
        self.start_continuous_analysis(ctx, position);
        if self.continuous && self.review_job.is_some() {
            ui.small("Continuous analysis pauses during game review.");
        }
        if terminal {
            ui.small("Game over in this position.");
        }
        if !self.lines.is_empty() {
            egui::Grid::new("engine-lines").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                for line in &self.lines {
                    let color = if weak_line(&self.lines, line) { BLUNDER } else { GREEN };
                    ui.label(RichText::new(&line.score).strong().color(color))
                        .on_hover_text("Positive favours White; negative favours Black.");
                    ui.add(egui::Label::new(&line.line).truncate());
                    ui.end_row();
                }
            });
        }
        if let Some(error) = &self.analysis_error {
            ui.colored_label(Color32::DARK_RED, error);
        }
        if self.engine_path.is_none() {
            ui.label("Choose a local Stockfish executable to enable offline analysis.");
            ui.hyperlink_to("Get Stockfish", "https://stockfishchess.org/download/");
        }
    }

    /// The open game's heading: its Title header, else its players; "Analysis board" for an unsaved board.
    fn game_title(&self) -> Option<String> {
        self.loaded.as_ref().map(|loaded| if loaded.id < 0 { "Analysis board".into() } else if !loaded.game.tag("Title").is_empty() { loaded.game.tag("Title").to_owned() } else { format!("{} — {}",loaded.game.tag("White"),loaded.game.tag("Black")) })
    }

    /// The game review's verdict on the move just played, the square it landed on, and the engine's choice when it differs.
    fn verdict(&self) -> Option<(engine::Quality, Square, Option<Move>)> {
        let replay = self.replay.as_ref()?;
        let review = self.loaded.as_ref()?.game.review.as_ref()?.moves.iter().find(|m| m.node == self.current)?;
        let before = replay.nodes[replay.nodes[self.current].parent?].position.as_ref()?;
        let played = parse_san(before, &replay.nodes[self.current].san)?;
        let suggested = review.best.split_whitespace().next().and_then(|san| parse_san(before, san)).filter(|&m| m != played);
        Some((review.quality, move_destination(played), suggested))
    }

    fn image_evaluation(&self, index: usize) -> Option<(f32, String)> {
        let pos = self.replay.as_ref()?.nodes[index].position.as_ref()?;
        let saved_score = self.loaded.as_ref().and_then(|g| g.game.review.as_ref())
            .and_then(|report| report.moves.iter().find(|m| m.node == index)).map(|m| m.score.as_str());
        evaluation_bar_value(pos, self.lines.first().map(|e| e.score.as_str()).or(saved_score))
    }

    // Reserve the same space throughout a GIF, even if only the final position has a result.
    fn image_parts_for(&self, mut parts: [bool; 6], nodes: &[usize]) -> [bool; 6] {
        parts[4] = parts[4] && nodes.iter().any(|&index| self.image_evaluation(index).is_some());
        parts
    }

    /// Paints the current position for Copy Board Image, using the active theme and selected parts.
    fn board_image(&self, ui: &mut egui::Ui, parts: [bool; 6], motion: Option<GifMotion>) -> Option<egui::Rect> {
        const SIDE: f32 = 400.0;
        let [coordinates, last_move, drawings, review, evaluation, caption] = parts;
        let replay = self.replay.as_ref()?;
        let node = &replay.nodes[self.current];
        let pos = node.position.as_ref()?;
        let value = if evaluation {
            let current = self.image_evaluation(self.current);
            match motion {
                Some(step) => glide_evaluation(current, self.image_evaluation(step.child), step.progress),
                None => current,
            }
        } else {
            None
        };
        let caption = caption.then(|| {
            let title = self.game_title().unwrap_or_default();
            if self.current == 0 { title } else { format!("{title}  ·  {}", replay.label(self.current)) }
        });
        let cell = SIDE / 8.0;
        let bind = if coordinates { 22.0 } else { 10.0 };
        let left = if evaluation { 28.0 + bind } else { 0.0 };
        let top = if caption.is_some() { 28.0 } else { 0.0 };
        let (rect, _) = ui.allocate_exact_size(Vec2::new(left + SIDE + 2.0 * bind, top + SIDE + 2.0 * bind), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        material(&painter, &self.bookcloth, rect, self.board_art.theme.frame(), 150.0);
        let origin = rect.min + Vec2::new(left + bind, top + bind);
        painter.rect_stroke(egui::Rect::from_min_size(origin, Vec2::splat(SIDE)), 0, egui::Stroke::new(3.0_f32, CLOTH_SHADOW), egui::StrokeKind::Outside);
        if let Some(text) = caption {
            let mut job = egui::text::LayoutJob::single_section(text, egui::TextFormat::simple(egui::FontId::proportional(15.0), IVORY));
            job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 2.0 * bind);
            let galley = painter.layout_job(job);
            painter.galley(egui::pos2(rect.center().x - galley.size().x / 2.0, rect.top() + (top + bind - galley.size().y) / 2.0), galley, IVORY);
        }
        if let Some((white_share, label)) = value {
            let bar = egui::Rect::from_min_size(egui::pos2(rect.left() + bind, origin.y), Vec2::new(28.0, SIDE));
            paint_evaluation(&painter, bar, white_share, white_share, label, self.flipped);
            painter.rect_stroke(bar, 0, egui::Stroke::new(1.0_f32, CLOTH_SHADOW), egui::StrokeKind::Outside);
        }
        let center = |s: Square| {
            let (file, rank) = (s.file() as usize, s.rank() as usize);
            let (col, row) = if self.flipped { (7 - file, rank) } else { (file, 7 - rank) };
            origin + Vec2::new((col as f32 + 0.5) * cell, (row as f32 + 0.5) * cell)
        };
        let previous = node.parent.and_then(|p| replay.nodes[p].position.as_ref()).filter(|_| last_move);
        let flights = motion.map(|step| moving_pieces(step.movement)).unwrap_or_default();
        let coordinate = Color32::from_rgb(214, 202, 176);
        for row in 0..8 { for col in 0..8 {
            let file = if self.flipped { 7 - col } else { col };
            let rank = if self.flipped { row } else { 7 - row };
            let square = Square::new((rank * 8 + file) as u32);
            let min = origin + Vec2::new(col as f32 * cell, row as f32 * cell);
            let square_rect = egui::Rect::from_min_size(min, Vec2::splat(cell));
            let changed = previous.is_some_and(|p| p.board().piece_at(square) != pos.board().piece_at(square));
            self.board_art.paint_square(&painter, square_rect, [col, row], changed, false);
            if let Some(piece) = pos.board().piece_at(square)
                && !flights.iter().flatten().any(|&(from, _)| from == square)
            {
                painter.image(self.board_art.pieces.id(), square_rect, piece_uv(piece), Color32::WHITE);
            }
            if coordinates && col == 0 { painter.text(min - Vec2::new(bind / 2.0 + 1.5, -cell / 2.0), egui::Align2::CENTER_CENTER, (rank + 1).to_string(), egui::FontId::proportional(11.0), coordinate); }
            if coordinates && row == 7 { painter.text(min + Vec2::new(cell / 2.0, cell + bind / 2.0 + 1.5), egui::Align2::CENTER_CENTER, ((b'a' + file as u8) as char).to_string(), egui::FontId::proportional(11.0), coordinate); }
        }}
        // In transit we still paint the previous position, including any piece about to be captured.
        if let Some(step) = motion {
            for (from, to) in flights.into_iter().flatten() {
                let piece = pos.board().piece_at(from)?;
                let at = center(from).lerp(center(to), step.progress);
                painter.image(self.board_art.pieces.id(), egui::Rect::from_center_size(at, Vec2::splat(cell)), piece_uv(piece), Color32::WHITE);
            }
            return Some(rect);
        }
        let verdict = self.verdict().filter(|_| review);
        if let Some((quality, _, Some(m))) = verdict
            && matches!(quality, engine::Quality::Inaccuracy | engine::Quality::Mistake | engine::Quality::Blunder)
        {
            let color = Color32::from_rgba_unmultiplied(CLOTH.r(), CLOTH.g(), CLOTH.b(), 190);
            paint_arrow(&painter, center(m.from().unwrap_or(m.to())), center(move_destination(m)), color, cell * 0.32, cell * 0.11, cell * 0.2);
        }
        if drawings && let Some(list) = self.loaded.as_ref().and_then(|l| l.game.drawings.get(&self.current)) {
            for &(from, to, brush) in list {
                paint_drawing(&painter, center(Square::new(from.into())), center(Square::new(to.into())), brush, cell);
            }
        }
        if let Some((quality, square, _)) = verdict {
            let radius = cell * 0.13;
            paint_badge(&painter, center(square) + Vec2::new(cell * 0.5 - radius * 0.9, -cell * 0.5 + radius * 0.9), radius, quality);
        }
        Some(rect)
    }

    /// File ▸ Copy Board Image…: a preview with what to include. Copy renders the preview off screen at twice the
    /// screen's resolution, so the clipboard gets exactly what it shows, sharper than a screenshot could be.
    /// Copy GIF renders every position of the main line the same way and animates them.
    fn board_image_dialog(&mut self, ctx: &egui::Context) {
        if !self.board_image {
            return;
        }
        let mut parts = self.image_parts;
        let (mut copy, mut gif, mut close, mut preview) = (false, false, false, None);
        let modal = egui::Modal::new(egui::Id::new("board-image")).show(ctx, |ui| {
            ui.heading("Copy board image");
            ui.add_space(8.0);
            ui.horizontal_top(|ui| {
                preview = self.board_image(ui, self.image_parts_for(parts, &[self.current]), None);
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    ui.set_width(178.0);
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    ui.spacing_mut().item_spacing.y = 9.0;
                    for (i, (on, label)) in parts.iter_mut().zip(IMAGE_PARTS).enumerate() {
                        if i == 0 {
                            ui.label(RichText::new("Board").strong());
                        } else if i == 3 {
                            ui.add_space(6.0);
                            ui.separator();
                            ui.label(RichText::new("Game details").strong());
                        }
                        ui.checkbox(on, label);
                    }
                });
            });
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                copy = ui.add(egui::Button::new(RichText::new("Copy image").color(Color32::WHITE)).fill(GREEN)).clicked();
                gif = ui.add_enabled(self.gif.is_none(), egui::Button::new("Copy GIF"))
                    .on_hover_text("Animate the main line at one second per move").clicked();
                close = ui.button("Cancel").clicked();
            });
        });
        if parts != self.image_parts {
            self.image_parts = parts;
            let hidden = parts.iter().enumerate().filter(|(_, on)| !**on).map(|(i, _)| 1 << i).sum();
            NSUserDefaults::standardUserDefaults().setInteger_forKey(hidden, ns_string!("BoardImageHidden"));
        }
        if copy && preview.is_some() {
            self.board_image = false;
            match self.render_board_images(ctx, parts, 2.0 * ctx.pixels_per_point(), &[self.current], |image, _| {
                ctx.copy_image(image);
                Ok(())
            }) {
                Ok(()) => {
                    self.status = ("Board image copied to the clipboard.".into(), Instant::now());
                }
                Err(e) => self.error = Some(format!("Could not copy the board image: {e}")),
            }
        } else if gif && let Some(replay) = self.replay.as_ref().filter(|_| preview.is_some()) {
            self.board_image = false;
            let mut line = vec![0];
            while let Some(&child) = replay.nodes[*line.last().unwrap()].children.first() {
                line.push(child);
            }
            // Live engine lines belong to the position on the board alone, so every frame uses the saved review.
            let lines = std::mem::take(&mut self.lines);
            let mut frames = GifFrames::default();
            let rendered = self.render_board_images(ctx, parts, 2.0, &line, |image, delay| frames.push(image, delay));
            self.lines = lines;
            match rendered {
                Ok(()) => {
                    let name = format!("{}.gif", self.game_title().filter(|t| !t.is_empty()).unwrap_or("Game".into()).replace(['/', ':'], "-"));
                    let ctx = ctx.clone();
                    self.status = (format!("Making a GIF of {} positions…", line.len()), Instant::now());
                    self.gif = Some(std::thread::spawn(move || {
                        let gif = frames.encode().map_err(|e| e.to_string());
                        ctx.request_repaint();
                        gif.map(|gif| (name, gif))
                    }));
                }
                Err(e) => self.error = Some(format!("Could not make the GIF: {e}")),
            }
        } else if close || modal.should_close() {
            self.board_image = false;
        }
    }

    /// Paints the board image of each of `nodes` into an off-screen framebuffer at `scale` pixels per point.
    fn render_board_images(&mut self, ctx: &egui::Context, parts: [bool; 6], scale: f32, nodes: &[usize], mut emit: impl FnMut(egui::ColorImage, u16) -> Result<(), String>) -> Result<(), String> {
        let gl = self.gl.clone().ok_or("OpenGL is not available")?;
        let parts = self.image_parts_for(parts, nodes);
        let off = egui::Context::default();
        off.set_fonts(ctx.fonts(|f| f.definitions().clone()));
        off.set_style(ctx.style());
        // Textures belong to the context that loaded them, so the art is loaded again for the off-screen one.
        let theme = self.board_art.theme;
        let bookcloth = std::mem::replace(&mut self.bookcloth, load_grain(&off, "board bookcloth", BOOKCLOTH));
        let art = std::mem::replace(&mut self.board_art, BoardArt::load(&off, theme, &self.bookcloth));
        let current = self.current;
        let mut painter = eframe::egui_glow::Painter::new(gl.clone(), "", None, false).map_err(|e| e.to_string());
        let images = match &mut painter {
            Ok(painter) => nodes.iter().enumerate().try_for_each(|(i, &node)| {
                self.current = node;
                let next = nodes.get(i + 1).and_then(|&child| {
                    let replay = self.replay.as_ref()?;
                    parse_san(replay.nodes[node].position.as_ref()?, &replay.nodes[child].san).map(|m| (child, m))
                });
                let hold = if i + 1 == nodes.len() { 300 } else if next.is_some() { 100 - GLIDE_STEPS * GLIDE_DELAY } else { 100 };
                emit(self.render_frame(&off, painter, parts, scale, None)?, hold)?;
                if let Some((child, movement)) = next {
                    for step in 1..=GLIDE_STEPS {
                        let t = step as f32 / (GLIDE_STEPS + 1) as f32;
                        let motion = GifMotion { movement, child, progress: t * t * (3.0 - 2.0 * t) };
                        emit(self.render_frame(&off, painter, parts, scale, Some(motion))?, GLIDE_DELAY)?;
                    }
                }
                Ok(())
            }),
            Err(e) => Err(e.clone()),
        };
        if let Ok(painter) = &mut painter {
            painter.destroy();
        }
        (self.current, self.bookcloth, self.board_art) = (current, bookcloth, art);
        images
    }

    /// One board image, painted by `off` (which owns the art's textures) through `painter`.
    fn render_frame(&self, off: &egui::Context, painter: &mut eframe::egui_glow::Painter, parts: [bool; 6], scale: f32, motion: Option<GifMotion>) -> Result<egui::ColorImage, String> {
        use eframe::glow::{self, HasContext};
        let mut input = egui::RawInput::default();
        input.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(scale);
        let mut rect = None;
        let out = off.run(input, |off| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(off, |ui| rect = self.board_image(ui, parts, motion));
        });
        let rect = rect.ok_or("there is no position to show")?;
        let ppp = out.pixels_per_point;
        let primitives = off.tessellate(out.shapes, ppp);
        let size = [(rect.max.x * ppp).ceil() as u32, (rect.max.y * ppp).ceil() as u32];
        let gl = painter.gl().clone();
        // SAFETY: eframe keeps the window's context current during update; the default framebuffer is rebound after.
        let image = unsafe {
            let texture = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, size[0] as i32, size[1] as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(None));
            let framebuffer = gl.create_framebuffer()?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(texture), 0);
            painter.clear(size, [0.0; 4]);
            painter.paint_and_update_textures(size, ppp, &primitives, &out.textures_delta);
            let image = painter.read_screen_rgba(size);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.delete_framebuffer(framebuffer);
            gl.delete_texture(texture);
            image
        };
        Ok(image.region(&rect, Some(ppp)))
    }

    fn apply_engine_line_count(&mut self) {
        NSUserDefaults::standardUserDefaults().setInteger_forKey(self.engine_lines as _, ns_string!("EngineLines"));
        self.analysis = None;
        self.lines.clear();
        self.analysis_done = false;
    }

    fn engine_settings(&mut self, ctx: &egui::Context) {
        if !self.engine_settings_open { return; }
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("stockfish-settings")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.heading("Stockfish settings");
            ui.horizontal(|ui| {
                ui.label("Lines");
                let before = self.engine_lines;
                egui::ComboBox::from_id_salt("engine-line-count")
                    .selected_text(self.engine_lines.to_string())
                    .show_ui(ui, |ui| {
                        for n in 1..=5 {
                            ui.selectable_value(&mut self.engine_lines, n, n.to_string());
                        }
                    })
                    .response
                    .on_hover_text("How many candidate moves Stockfish calculates and shows as arrows");
                if self.engine_lines != before {
                    self.apply_engine_line_count();
                }
            });
            ui.horizontal(|ui| {
                ui.label("Max depth");
                let changed = ui
                    .add(egui::DragValue::new(&mut self.engine_max_depth).range(0..=99).speed(0.2)
                        .custom_formatter(|n, _| if n == 0.0 { "Unlimited".into() } else { format!("{n}") }))
                    .on_hover_text("Continuous analysis stops at this depth until the position changes; 0 is unlimited")
                    .changed();
                if changed {
                    NSUserDefaults::standardUserDefaults().setInteger_forKey(self.engine_max_depth as _, ns_string!("EngineMaxDepth"));
                    self.analysis = None;
                    self.lines.clear();
                    self.analysis_done = false;
                }
            });
            section(ui, "Engine settings", "");
            if let Some(path) = &self.engine_path {
                ui.small(path.display().to_string());
            }
            if ui.button("Choose Stockfish…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .set_title("Choose the Stockfish executable")
                    .pick_file()
            {
                self.analysis = None;
                self.review_job = None;
                self.lines.clear();
                self.analysis_error = None;
                self.analysis_done = false;
                self.review_error = None;
                self.engine_path = Some(path);
            }
            ui.small("Runs locally on one CPU thread. No game data is uploaded.");
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close = ui.button("Done").clicked();
            });
        });
        if close || modal.should_close() {
            self.engine_settings_open = false;
        }
    }

    fn review_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(6.0);
        ui.separator();
        let heading = ui.add(egui::Button::new(RichText::new("Game review").size(12.0).color(MUTED))
            .right_text(RichText::new("Main line · 0.5 s/move").size(11.5).color(MUTED))
            .min_size(Vec2::new(ui.available_width(), 24.0)).frame(false));
        let id = ui.make_persistent_id(("review expanded", self.loaded.as_ref().map(|g| g.id)));
        let has_report = self.loaded.as_ref().is_some_and(|l| l.game.review.is_some());
        let mut expanded = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(has_report);
        let shortcut = egui::KeyboardShortcut::new(CMD_SHIFT, egui::Key::R);
        let run = self.loaded.is_some() && !self.loading && self.engine_path.is_some()
            && self.review_job.is_none() && shortcut_pressed(&heading, &shortcut);
        if heading.on_hover_text("Show or hide the game review").clicked() || run {
            expanded = run || !expanded;
            ui.data_mut(|d| d.insert_temp(id, expanded));
        }
        if expanded || self.review_job.is_some() || self.review_error.is_some() {
            self.review_content(ui, ctx, run);
        }
    }

    fn review_content(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, run: bool) {
        if self.review_job.is_some() {
            let (done, total) = self.review_progress;
            ui.add(
                egui::ProgressBar::new(done as f32 / total.max(1) as f32)
                    .fill(DESK_PROGRESS)
                    .text(format!("{done} / {total} positions")),
            );
            if keyed(ui.button("Stop game review"), CMD, egui::Key::Period, "") {
                self.review_job = None;
                self.review_error =
                    Some("Review stopped. Any previous completed report is kept.".into());
            }
        } else if ui.add_enabled(
            self.loaded.is_some() && !self.loading && self.engine_path.is_some(),
            egui::Button::new(RichText::new("Analyze whole game").font(desk_bold(14.0)))
                .min_size(Vec2::new(ui.available_width(), 36.0))
                .fill(DESK_ACTION_FILL)
                .stroke(egui::Stroke::new(1.0_f32, DESK_ACTION_STROKE))
                .corner_radius(10),
        ).on_hover_text("⌘⇧R").clicked() || run {
            self.analysis = None;
            self.review_error = None;
            match self.loaded.as_ref().unwrap().game.mainline_positions() {
                Ok(positions) if positions.len() > 1 => {
                    self.review_progress = (0, positions.len());
                    self.review_job = Some(engine::start_review(
                        self.engine_path.clone().unwrap(),
                        positions,
                        ctx.clone(),
                    ));
                }
                Ok(_) => {
                    self.review_error = Some("The original game has no moves to analyze.".into())
                }
                Err(e) => self.review_error = Some(e.to_string()),
            }
        }
        if let Some(error) = &self.review_error {
            ui.colored_label(Color32::DARK_RED, error);
        }
        if let Some(report) = self.loaded.as_ref().and_then(|g| g.game.review.as_ref()) {
            if self.review_job.is_some() {
                ui.small("Previous completed report");
            }
            if report.milliseconds_per_position == 0 {
                ui.small("From the evaluations in the PGN. They name no best moves; Analyze whole game for Stockfish's.");
            }
            review_summary(ui, report);
        }
    }

    fn workspace_chrome(&mut self, ctx: &egui::Context) {
        let cloth = self.bookcloth.clone();
        egui::TopBottomPanel::top("toolbar")
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(CLOTH)
                    .inner_margin(egui::Margin::symmetric(22, 7)),
            )
            .show(ctx, |ui| {
                let rect = ui.max_rect().expand2(Vec2::new(22.0, 7.0));
                material(ui.painter(), &cloth, rect, CLOTH, 150.0);
                // Rounded spine edge: a lit top thread and a deep shadow along the bottom.
                ui.painter().hline(rect.x_range(), rect.top() + 0.5, egui::Stroke::new(1.0_f32, GREEN));
                ui.painter().hline(rect.x_range(), rect.bottom() - 1.0, egui::Stroke::new(2.0_f32, CLOTH_SHADOW));
                ui.visuals_mut().override_text_color = Some(IVORY);
                let w = &mut ui.visuals_mut().widgets;
                w.inactive.bg_stroke = egui::Stroke::new(1.0_f32, CLOTH_SHADOW);
                w.hovered.bg_stroke = egui::Stroke::new(1.0_f32, Color32::from_rgb(90, 120, 96));
                w.noninteractive.fg_stroke.color = Color32::from_rgb(140, 160, 140);
                ui.horizontal(|ui| {
                    // The titlebar is transparent, with native traffic lights over the leading edge.
                    ui.add_space((92.0 / ctx.zoom_factor() - 22.0).max(0.0));
                    ui.image((self.header_icon.id(), Vec2::splat(27.0)));
                    ui.label(RichText::new("ChessLib").size(17.0).color(IVORY));
                    if self.importing {
                        ui.spinner();
                        ui.small(format!(
                            "Importing · {} added · {} duplicates",
                            self.progress.imported, self.progress.duplicates
                        ));
                        if keyed(ui.add(egui::Button::new("Stop").fill(GREEN)), CMD, egui::Key::Period, "Stop import") {
                            self.cancel.store(true, Ordering::Relaxed);
                        }
                    } else if self.exporting {
                        ui.spinner();
                        ui.small("Exporting PGN…");
                    } else if let Some(remaining) = Duration::from_secs(5).checked_sub(self.status.1.elapsed())
                        && !self.status.0.is_empty()
                    {
                        let text = egui::WidgetText::from(RichText::new(&self.status.0).small()).into_galley(
                            ui, Some(egui::TextWrapMode::Truncate), 240.0, egui::TextStyle::Small,
                        );
                        ui.label(text);
                        ctx.request_repaint_after(remaining);
                    }
                    let drag_left = ui.available_rect_before_wrap().left();
                    let drag_right = ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.play.is_some() {
                            self.leave_play_button(ui, Some(GREEN));
                        } else {
                            if ui
                                .add_enabled(self.engine_path.is_some() || self.lc0.is_some(), egui::Button::new("Play vs computer").fill(GREEN))
                                .on_hover_text("P")
                                .on_disabled_hover_text("Choose a Stockfish executable, or install lc0 for Maia, to play")
                                .clicked()
                            {
                                self.play_setup = Some(NEW_PLAY);
                            }
                            if keyed(
                                ui.add_enabled(self.replay.as_ref().is_some_and(|r| r.nodes.len() > 1), egui::Button::new("Move practice").fill(GREEN))
                                    .on_disabled_hover_text("Open a game or study with moves to practise"),
                                CMD,
                                egui::Key::M,
                                "A student plays this game's lines from memory for the side at the bottom of the board; missed moves come back first",
                            ) {
                                self.open_practice_setup();
                            }
                            if keyed(ui.add(egui::Button::new("Train on mistakes").fill(GREEN)), CMD, egui::Key::T, "Replay positions where reviewed games went wrong") {
                                self.train_setup = true;
                            }
                        }
                        ui.add_space(8.0);
                        let sounds = ui.checkbox(&mut self.sounds_enabled, RichText::new("Sounds").color(IVORY));
                        if sounds.changed() {
                            NSUserDefaults::standardUserDefaults()
                                .setBool_forKey(!self.sounds_enabled, ns_string!("MuteBoardSounds"));
                        }
                        sounds.rect.left()
                    }).inner;
                    if drag_right > drag_left {
                        let drag_rect = egui::Rect::from_x_y_ranges(drag_left..=drag_right, rect.top()..=ui.min_rect().bottom() + 7.0);
                        let drag = ui.interact(drag_rect, ui.id().with("window-drag"), egui::Sense::click_and_drag());
                        if drag.drag_started_by(egui::PointerButton::Primary) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                    }
                });
            });
        if self.play.is_none() && self.shown[LIBRARY] {
            self.sidebar(ctx);
        }
    }

    fn leave_play_button(&mut self, ui: &mut egui::Ui, fill: Option<Color32>) {
        let Some(play) = &self.play else { return };
        let label = if play.train.is_some() {
            "Leave training"
        } else if play.practice.is_some() {
            "Leave practice"
        } else {
            "Leave game"
        };
        let button = egui::Button::new(label);
        let button = match fill {
            Some(fill) => button.fill(fill),
            None => button,
        };
        if keyed(ui.add(button), CMD, egui::Key::L, "") {
            self.leave_play();
        }
    }

    fn notebook(&mut self, ctx: &egui::Context, fullscreen: bool) {
        drag_panel_width(ctx, "notebook", false, &mut self.notebook_width, 260.0..=720.0, ns_string!("NotebookWidth"));
        egui::SidePanel::right("notebook")
            .exact_width(self.notebook_width)
            .resizable(true)
            .show_separator_line(true)
            .frame(egui::Frame::new().fill(STUDY_PAPER).inner_margin(egui::Margin::symmetric(20, 18)))
            .show(ctx, |ui| {
                let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(ui.max_rect()));
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);
                ui.spacing_mut().button_padding = Vec2::new(9.0, 5.0);
                let visuals = ui.visuals_mut();
                visuals.extreme_bg_color = LIBRARY_FIELD;
                visuals.widgets.noninteractive.bg_stroke.color = LIBRARY_RULE;
                visuals.widgets.inactive.weak_bg_fill = LIBRARY_FIELD;
                visuals.widgets.inactive.bg_stroke.color = LIBRARY_RULE;
                // Leave room for the study controls until the reader chooses a sheet height.
                let auto_height = (ui.available_height() - 118.0
                    - if self.shown[NOTES] { 160.0 } else { 0.0 }
                    - if self.shown[STOCKFISH] { 95.0 } else { 0.0 }
                    - if self.shown[REVIEW] { 35.0 } else { 0.0 }).max(120.0);
                let mut moves_height = if self.moves_height > 0.0 { self.moves_height } else { auto_height };
                let practising = self.practising();
                let scroll = egui::ScrollArea::vertical();
                // Each practice session opens at the top, even if the study desk was scrolled.
                let scroll = if fullscreen {
                    scroll.id_salt("fullscreen-play")
                } else if practising {
                    scroll.id_salt(("practice-desk", self.load_seq))
                } else {
                    scroll.id_salt("study-desk")
                };
                scroll
                    .show(ui, |ui| {
                        if fullscreen {
                            self.play_panel(ui, ctx);
                            self.leave_play_button(ui, None);
                            return;
                        }
                        if practising {
                            self.play_panel(ui, ctx);
                            ui.add_space(6.0);
                        }
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("STUDY DESK").font(desk_bold(10.5)).extra_letter_spacing(1.0).color(MUTED));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if let Some(loaded) = &mut self.loaded {
                                    let marked = loaded.game.bookmarks.contains(&self.current);
                                    if bookmark_button(ui, marked, self.current > 0 && self.play.is_none()).clicked() {
                                        if marked { loaded.game.bookmarks.remove(&self.current); } else { loaded.game.bookmarks.insert(self.current); }
                                        self.dirty = true;
                                    }
                                    if self.play.is_none() {
                                        let menu = egui::containers::menu::MenuButton::from_button(
                                            egui::Button::new("⋯").frame(false),
                                        ).config(egui::containers::menu::MenuConfig::new()
                                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside));
                                        let (button, _) = menu.ui(ui, |ui| {
                                            if ui.checkbox(&mut self.full_move_tree, "Full variation tree").changed() {
                                                self.scrolled_node = None;
                                                ui.close();
                                            }
                                            if ui.button("Line tree…").on_hover_text("Every line at once · T").clicked() {
                                                self.line_tree = Some(false);
                                                ui.close();
                                            }
                                            if self.current > 0 {
                                                ui.separator();
                                                ui.label("Position tags");
                                                let tags = loaded.game.position_labels.entry(self.current).or_default();
                                                let known = self.page.as_ref().map(|p| p.labels.as_slice()).unwrap_or_default();
                                                self.dirty |= tag_editor(ui, tags, known, &mut self.tag_draft, "position");
                                                if tags.is_empty() { loaded.game.position_labels.remove(&self.current); }
                                            }
                                        });
                                        button.on_hover_text("Move list options and position tags");
                                    }
                                }
                            });
                        });
                        ui.label(RichText::new("Moves & notes").font(desk_bold(17.0)));
                        ui.add_space(3.0);
                        if self.loaded.is_none() {
                            ui.label(
                                "Select a game to explore its moves and write your own notes.",
                            );
                            return;
                        }
                        let mut rebuild = false;
                        let editable = self.play.is_none();
                        if self.shown[MOVES] && let Some(replay) = &self.replay {
                            let mut next = self.current;
                            let frame = egui::Frame::new().fill(STUDY_SHEET).stroke(egui::Stroke::new(1.0_f32, LIBRARY_RULE))
                                .corner_radius(6).inner_margin(9);
                            frame.show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("moves")
                                    .max_height(moves_height)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        let Some(loaded) = &mut self.loaded else { return };
                                        let mut sheet = Sheet {
                                            replay,
                                            board_art: &self.board_art,
                                            flipped: self.flipped,
                                            first_added: loaded.game.first_added(replay),
                                            loaded,
                                            folded: &mut self.folded,
                                            current: self.current,
                                            scroll: self.scrolled_node != Some(self.current),
                                            editable,
                                            practising,
                                            next,
                                            rebuild: false,
                                            edited: false,
                                            delete_from: None,
                                        };
                                        sheet.show(ui, self.full_move_tree || !editable);
                                        next = sheet.next;
                                        rebuild = sheet.rebuild;
                                        if sheet.edited {
                                            self.dirty = true;
                                        }
                                        if sheet.delete_from.is_some() {
                                            self.delete_from = sheet.delete_from;
                                        }
                                    });
                            });
                            let main = replay.line(0);
                            if !main.contains(&self.current) && !practising && ui.button("Return to main line").clicked() {
                                // Back to the game move the side line branched from.
                                next = self.current;
                                while !main.contains(&next) {
                                    next = replay.nodes[next].parent.unwrap();
                                }
                            }
                            self.scrolled_node = Some(self.current);
                            if !practising {
                                self.current = next;
                            }
                            if let Some(warning) = &replay.warning {
                                ui.colored_label(Color32::from_rgb(163, 91, 36), warning);
                            }
                        }
                        // Promoting or deleting changes the tree's order and IDs, so rebuild it from the saved edit.
                        if rebuild && let Some(loaded) = &self.loaded {
                            self.replay = loaded.game.replay().ok();
                            self.scrolled_node = None;
                            self.folded.clear();
                            // Node numbers may have changed, so the board does not glide or click from the old number.
                            self.board_position = Some((loaded.id, self.current));
                        }
                        if self.play.is_none() {
                            if self.shown[MOVES] {
                                if resize_rule(ui, &mut moves_height, 80.0..=auto_height.max(900.0), ns_string!("MovesHeight")) {
                                    self.moves_height = moves_height;
                                }
                                if let Some(replay) = &self.replay
                                    && let Some(next) = continuations(ui, replay, self.current)
                                {
                                    self.current = next;
                                }
                            }
                            // Notes, like moves, wait for Save (⌘S) or Discard.
                            if self.shown[NOTES] {
                                let title = self
                                    .replay
                                    .as_ref()
                                    .filter(|_| self.current > 0)
                                    .map(|r| format!("Notes after {}", r.label(self.current)))
                                    .unwrap_or_else(|| "Game notes".into());
                                header(ui, title, if self.dirty { "Unsaved" } else { "Saved" });
                            }
                            if self.shown[NOTES] && let Some(loaded) = &mut self.loaded {
                                let note = loaded.notes.entry(self.current).or_default();
                                let response = ui.add(egui::TextEdit::multiline(note)
                                    .id_salt((loaded.id, self.current))
                                    .hint_text("Plans, ideas, things to remember…")
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(3)
                                    .font(egui::FontId::proportional(13.0))
                                    .margin(egui::Margin::symmetric(10, 9)));
                                if response.changed() {
                                    self.dirty = true;
                                }
                            }
                            if self.shown[STOCKFISH] {
                                self.engine_panel(ui, ctx);
                            } else {
                                self.background_engine(ctx);
                            }
                            if self.shown[REVIEW] {
                                self.review_panel(ui, ctx);
                            }
                        } else if !practising {
                            self.play_panel(ui, ctx);
                        }
                        if !self.shown[DETAILS] {
                            return;
                        }
                        ui.add_space(6.0);
                        ui.separator();
                        ui.collapsing("Game details & PGN", |ui| {
                            if let Some(loaded) = &self.loaded {
                                for (key, value) in &loaded.game.tags {
                                    ui.label(format!("{key}: {value}"));
                                }
                                let mut pgn = loaded
                                    .game
                                    .export(&loaded.notes)
                                    .unwrap_or_else(|e| format!("Cannot export this game: {e}"));
                                ui.add(
                                    egui::TextEdit::multiline(&mut pgn)
                                        .font(egui::TextStyle::Monospace)
                                        .desired_width(f32::INFINITY)
                                        .interactive(false),
                                );
                            }
                        });
                    });
            });
    }
    fn board(&mut self, ctx: &egui::Context, fullscreen: bool) {
        let cloth = self.bookcloth.clone();
        egui::CentralPanel::default().frame(egui::Frame::new().fill(PAPER).inner_margin(24)).show(ctx,|ui| {
            let desk = ui.max_rect().expand(24.0);
            material(ui.painter(), &cloth, desk, PAPER, 300.0);
            top_shadow(ui.painter(), desk, 10);
            let title = self.game_title();
            // The window is named after the open game, as its heading below.
            let window = title.clone().unwrap_or_else(|| "ChessLib".into());
            if ctx.input(|i| i.viewport().title.as_deref() != Some(window.as_str())) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(window));
            }
            if fullscreen || self.replay.is_some() {
                board_fullscreen_button(ui, fullscreen);
            }
            let (Some(loaded), Some(title)) = (self.loaded.as_ref(), title) else { return };
            if !fullscreen && self.shown[HEADER] {
                let subtitle = match &self.play {
                    Some(play) if play.train.is_some() => "Train on mistakes  ·  find the better move".into(),
                    Some(Play { practice: Some(p), .. }) => format!("Move practice  ·  {} plays {} from memory", p.student.1, if p.color == Color::White { "White" } else { "Black" }),
                    Some(play) => format!("Play vs computer  ·  you play {}", if play.settings.human == Color::White { "White" } else { "Black" }),
                    None if loaded.id < 0 => "Not saved to the library  ·  paste a FEN (⌘V) to set up a position".into(),
                    None => workspace_subtitle(&loaded.game),
                };
                let saved = loaded.id >= 0;
                let mut header = ui.available_rect_before_wrap();
                let inline = self.replay.is_some() && header.width() >= MATERIAL_PANEL_WIDTH + 340.0;
                let panel_top = header.right_top() - Vec2::new(MATERIAL_PANEL_WIDTH + 20.0, 0.0);
                if inline {
                    header.max.x = panel_top.x - 12.0;
                }
                ui.scope_builder(egui::UiBuilder::new().max_rect(header), |ui| {
                    ui.label(RichText::new("GAME WORKSPACE").size(11.0).strong().color(GREEN));
                    ui.horizontal_wrapped(|ui| {
                        ui.heading(title);
                        let starred = self.loaded.as_ref().unwrap().starred;
                        if self.play.is_none() && !saved && !self.loading && keyed(ui.button("Board editor"), CMD, egui::Key::B, "")
                            && let Some(position) = self.replay.as_ref().and_then(|r| r.nodes[self.current].position.as_ref())
                        {
                            self.board_editor = Some(BoardEditor { setup: position.to_setup(EnPassantMode::Always), piece: Some(Color::White.pawn()) });
                        }
                        if self.play.is_none() && !saved && keyed(ui.button("Save to library"), CMD_SHIFT, egui::Key::S, "") {
                            self.save_analysis(ctx);
                        }
                        if self.play.is_none() && saved && keyed(ui.add(egui::Button::new(RichText::new(if starred { "★" } else { "☆" }).color(if starred { RIBBON } else { MUTED }))), CMD, egui::Key::D, "Favourite this game") {
                            self.save_meta(move |l| l.starred = !starred);
                        }
                        if self.play.is_none() && ui.button("New board").on_hover_text("A fresh, unsaved board · ⌘N").clicked() {
                            self.new_board();
                        }
                        // Save/Discard always take their space (hidden when clean) so the row never rewraps and the board never jumps.
                        if self.play.is_none() && saved {
                            let pending = self.pending();
                            if ui.add_visible(pending, egui::Button::new(RichText::new("Save").color(Color32::WHITE)).fill(GREEN)).on_hover_text("Save your changes to this game · ⌘S").clicked() {
                                self.save();
                            }
                            if ui.add_visible(pending, egui::Button::new("Discard")).on_hover_text("Go back to the last saved version").clicked() {
                                self.discard();
                            }
                        }
                    });
                    if !subtitle.is_empty() {
                        ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
                    }
                    if self.play.is_none() && saved {
                        let known = self.page.as_ref().map(|p| p.labels.as_slice()).unwrap_or_default();
                        let loaded = self.loaded.as_mut().unwrap();
                        if tag_editor(ui, &mut loaded.game.labels, known, &mut self.tag_draft, "game") {
                            let labels = loaded.game.labels.clone();
                            self.save_meta(move |l| l.game.labels = labels.clone());
                        }
                    }
                });
                if let Some(node) = self.replay.as_ref().and_then(|replay| replay.nodes.get(self.current))
                    && let Some(position) = &node.position
                {
                    let width = MATERIAL_PANEL_WIDTH.min(ui.available_width());
                    let top = if inline { panel_top } else {
                        egui::pos2(ui.max_rect().right() - width, ui.cursor().top())
                    };
                    let panel = egui::Rect::from_min_size(top, Vec2::new(width, 50.0));
                    let first = Color::from_black(self.flipped);
                    material_panel(ui, panel, self.board_art.pieces.id(), node.captures, first, engine::material_balance(position, first));
                    if panel.bottom() > ui.cursor().top() {
                        ui.advance_cursor_after_rect(panel);
                    }
                }
                ui.add_space(14.0);
            }
            if self.loading { ui.spinner(); }
            let Some(replay) = &self.replay else {
                ui.label("Board unavailable for this game. You can still add game notes and export it.");
                return;
            };
            let pos = replay.nodes[self.current].position.as_ref().unwrap();
            // Layout: evaluation bar, a gap, then the clothbound cover with a 22px binding margin
            // that carries the coordinates around the squares.
            const BIND: f32 = 22.0;
            // Room below for the controls row, plus the review graph or its hint line when shown.
            let has_review = self.loaded.as_ref().is_some_and(|l| l.game.review.is_some());
            let reserve = if fullscreen || !self.shown[GRAPH] { 42.0 } else if has_review { 125.0 } else if self.play.is_some() { 52.0 } else { 75.0 };
            // A game with Lichess clocks keeps room right of the board for them.
            let has_clocks = self.loaded.as_ref().is_some_and(|l| l.game.tokens.iter().any(|t| matches!(t, crate::pgn::Token::Comment(c) if c.contains("[%clk "))));
            let room = if has_clocks { 80.0 } else { 0.0 };
            let side = (ui.available_width()-64.0-BIND-room).min(ui.available_height()-reserve-2.0*BIND).max(240.0);
            let cell = side/8.0;
            // Centre the squares in the desk; the evaluation bar hangs to their left, so a narrow window
            // shifts the board right just enough to keep the bar on screen, and left just enough for the clocks.
            let (row,_) = ui.allocate_exact_size(Vec2::new(ui.available_width(),side+2.0*BIND),egui::Sense::hover());
            let left = (row.center().x - side/2.0 - 64.0).min(row.right() - side - 64.0 - BIND - room).max(row.left());
            let rect = egui::Rect::from_min_size(egui::pos2(left, row.top()), Vec2::new(side+64.0+BIND,side+2.0*BIND));
            let origin = rect.min+Vec2::new(64.0,BIND);
            let squares = egui::Rect::from_min_size(origin, Vec2::splat(side));
            let cover = squares.expand(BIND);
            let painter = ui.painter();
            painter.add(egui::Shadow { offset: [0, 10], blur: 26, spread: 0, color: Color32::from_black_alpha(80) }.as_shape(cover, 6));
            painter.add(egui::Shadow { offset: [0, 2], blur: 3, spread: 0, color: Color32::from_black_alpha(70) }.as_shape(cover, 6));
            material(painter, &cloth, cover, self.board_art.theme.frame(), 150.0);
            painter.rect_stroke(cover, 2, egui::Stroke::new(1.0_f32, CLOTH_SHADOW), egui::StrokeKind::Inside);
            painter.hline(cover.x_range().shrink(2.0), cover.top() + 1.5, egui::Stroke::new(1.0_f32, Color32::from_white_alpha(28)));
            // Squares sit in a shallow recess pressed into the cover.
            painter.rect_stroke(squares, 0, egui::Stroke::new(3.0_f32, CLOTH_SHADOW), egui::StrokeKind::Outside);
            painter.hline(squares.x_range().expand(3.0), squares.bottom() + 3.5, egui::Stroke::new(1.0_f32, Color32::from_white_alpha(30)));
            if has_clocks {
                // Each side's clock after its latest move, by its edge of the board as on Lichess; the side to move's in cloth.
                let mut clocks = [None, None];
                let mut node = self.current;
                while let Some(parent) = replay.nodes[node].parent && clocks.iter().any(Option::is_none) {
                    let clock = &mut clocks[replay.half_move(node) % 2];
                    if clock.is_none() { *clock = replay.command(node, "clk"); }
                    node = parent;
                }
                for (white, y, align) in [(self.flipped, squares.top(), egui::Align2::LEFT_TOP), (!self.flipped, squares.bottom(), egui::Align2::LEFT_BOTTOM)] {
                    let Some(clock) = clocks[usize::from(!white)] else { continue };
                    let running = pos.turn().is_white() == white;
                    let text = clock.strip_prefix("0:").unwrap_or(clock);
                    let galley = painter.layout_no_wrap(text.into(), egui::FontId::proportional(16.0), if running { IVORY } else { INK });
                    let chip = align.anchor_size(egui::pos2(cover.right() + 10.0, y), galley.size() + Vec2::new(16.0, 8.0));
                    painter.rect(chip, 4, if running { CLOTH } else { PAPER }, egui::Stroke::new(1.0_f32, CLOTH_SHADOW), egui::StrokeKind::Inside);
                    painter.galley(chip.center() - galley.size() / 2.0, galley, INK);
                }
            }
            if self.shown[EVALUATION_BAR] && self.play.as_ref().is_none_or(|p| p.settings.show_evaluation) {
            let saved_score = self.loaded.as_ref().and_then(|g| g.game.review.as_ref())
                .and_then(|report| report.moves.iter().find(|m| m.node == self.current)).map(|m| m.score.as_str());
            let score = self.lines.first().map(|e| e.score.as_str()).or(saved_score);
            let evaluation = evaluation_bar_value(pos, score);
            let bar = egui::Rect::from_min_size(egui::pos2(rect.min.x + 4.0, origin.y), Vec2::new(28.0, side));
            let bar_label = evaluation.as_ref().map(|(_, label)| format!("Evaluation: {label}. Positive favours White; negative favours Black."))
                .unwrap_or_else(|| "No evaluation for this position. Run analysis to see the advantage.".into());
            let response = ui.interact(bar, ui.id().with("evaluation-bar"), egui::Sense::hover());
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &bar_label));
            response.on_hover_text(bar_label);
            let painter = ui.painter();
            // A groove cut into the desk: lit lower edge outside, shadow inside the top.
            painter.rect_stroke(bar.expand(1.0), 4, egui::Stroke::new(1.0_f32, Color32::from_white_alpha(140)), egui::StrokeKind::Outside);
            if let Some((white_share, label)) = evaluation {
                let fill = ctx.animate_value_with_time(ui.id().with("evaluation-bar-fill"), white_share, 0.4);
                paint_evaluation(painter, bar, white_share, fill, label, self.flipped);
            } else {
                painter.rect_filled(bar, 0.0, Color32::from_rgb(232, 218, 194));
                painter.text(bar.center(), egui::Align2::CENTER_CENTER, "—", egui::FontId::proportional(12.0), INK);
            }
            top_shadow(painter, bar, 4);
            painter.vline(bar.left() + 0.5, bar.y_range(), egui::Stroke::new(1.0_f32, Color32::from_black_alpha(40)));
            painter.rect_stroke(bar, 0.0, egui::Stroke::new(1.0_f32, BEVEL), egui::StrokeKind::Outside);
            }
            let painter = ui.painter();
            let legal = pos.legal_moves();
            // Against the computer, only the player's own pieces move.
            let can_move = !self.loading && self.play.as_ref().is_none_or(|p| p.settings.human == pos.turn());
            let mut clicked = None;
            let mut dragged = None;
            let mut drop = false;
            let square_at = |p: egui::Pos2| {
                let (c, r) = ((((p.x - origin.x) / cell) as usize).min(7), (((p.y - origin.y) / cell) as usize).min(7));
                let (f, rk) = if self.flipped { (7 - c, r) } else { (c, 7 - r) };
                Square::new((rk * 8 + f) as u32)
            };
            // Lichess colours: green, Shift red, Option blue, both yellow.
            let brush = match ctx.input(|i| (i.modifiers.shift, i.modifiers.alt || i.modifiers.ctrl)) {
                (false, false) => 'G',
                (true, false) => 'R',
                (false, true) => 'B',
                (true, true) => 'Y',
            };
            let mut drawn = None;
            let mut sketch = None;
            let mut wipe = false;
            let center = |s: Square| {
                let (file, rank) = (s.file() as usize, s.rank() as usize);
                let (col, row) = if self.flipped { (7 - file, rank) } else { (file, 7 - rank) };
                origin + Vec2::new((col as f32 + 0.5) * cell, (row as f32 + 0.5) * cell)
            };
            let draw_piece = |piece: shakmaty::Piece, at: egui::Pos2| {
                painter.image(self.board_art.pieces.id(), egui::Rect::from_center_size(at, Vec2::splat(cell)), piece_uv(piece), Color32::WHITE);
            };
            let mut sliding = Vec::new();
            let mut progress = 1.0;
            if let Some((node, started)) = self.slide
                && let Some(before) = replay.nodes.get(node).and_then(|n| n.position.as_ref())
                && started.elapsed().as_secs_f32() < SLIDE
            {
                let t = started.elapsed().as_secs_f32() / SLIDE;
                progress = 1.0 - (1.0 - t).powi(3);
                sliding = slides(before.board(), pos.board());
                ctx.request_repaint();
            }
            for row in 0..8 { for col in 0..8 {
                let file = if self.flipped { 7-col } else { col };
                let rank = if self.flipped { row } else { 7-row };
                let square = Square::new((rank*8+file) as u32);
                let min = origin+Vec2::new(col as f32*cell,row as f32*cell);
                let square_rect = egui::Rect::from_min_size(min,Vec2::splat(cell));
                let changed = replay.nodes[self.current].parent.and_then(|id| replay.nodes[id].position.as_ref())
                    .is_some_and(|previous| previous.board().piece_at(square) != pos.board().piece_at(square));
                self.board_art.paint_square(painter, square_rect, [col, row], changed, self.selected_square == Some(square));
                let destination = self.selected_square.is_some_and(|from| legal.iter().any(|m| m.from() == Some(from) && move_destination(*m) == square));
                if destination { painter.circle_filled(square_rect.center(), cell * 0.12, Color32::from_black_alpha(75)); }
                let piece = pos.board().piece_at(square);
                let square_label = piece.map(|piece| format!("{square}: {:?} {:?}", piece.color, piece.role)).unwrap_or_else(|| format!("{square}: empty"));
                let response = ui.interact(square_rect, ui.id().with(("square", square)), egui::Sense::click_and_drag());
                response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, !self.loading, &square_label));
                let own_piece = piece.filter(|p| p.color == pos.turn() && can_move);
                let primary = egui::PointerButton::Primary;
                if response.drag_started_by(primary) && own_piece.is_some() { self.selected_square = Some(square); }
                if self.selected_square == Some(square) && own_piece.is_some() {
                    if response.dragged_by(primary) { dragged = own_piece; }
                    // A drop is handled as a click on the square under the pointer.
                    if response.drag_stopped_by(primary) && let Some(p) = ctx.pointer_interact_pos() && squares.contains(p) {
                        clicked = Some(square_at(p));
                        drop = true;
                    }
                }
                if response.clicked() { clicked = Some(square); }
                wipe |= response.clicked() || response.drag_started_by(primary);
                let secondary = egui::PointerButton::Secondary;
                if response.secondary_clicked() { drawn = Some((square, square)); }
                if let Some(p) = ctx.pointer_interact_pos().filter(|p| squares.contains(*p)) {
                    if response.dragged_by(secondary) { sketch = Some((square, square_at(p))); }
                    if response.drag_stopped_by(secondary) { drawn = Some((square, square_at(p))); }
                }
                // Coordinates stamped into the cover cloth.
                let coordinate = Color32::from_rgb(214, 202, 176);
                if col==0 { painter.text(min-Vec2::new(BIND/2.0+1.5,-cell/2.0),egui::Align2::CENTER_CENTER,(rank+1).to_string(),egui::FontId::proportional(11.0),coordinate); }
                if row==7 { painter.text(min+Vec2::new(cell/2.0,cell+BIND/2.0+1.5),egui::Align2::CENTER_CENTER,((b'a'+file as u8) as char).to_string(),egui::FontId::proportional(11.0),coordinate); }
                // A captured piece stays put until the capturer lands on it.
                let arriving = sliding.iter().find(|s| s.2 == square);
                let shown = match arriving { Some(s) => s.3, None => piece };
                if let Some(piece) = shown && !(dragged.is_some() && self.selected_square == Some(square)) {
                    draw_piece(piece, square_rect.center());
                }
            }}
            // Drawn after the squares so a gliding piece passes over the others.
            for &(piece, from, to, _) in &sliding {
                draw_piece(piece, center(from) + (center(to) - center(from)) * progress);
            }
            // A left click or drag on the board wipes this move's drawings, as on a Lichess board.
            if wipe && let Some(loaded) = &mut self.loaded && loaded.game.drawings.remove(&self.current).is_some() {
                self.dirty = true;
            }
            // Drawing the same shape again removes it; a new colour replaces the old one.
            if let Some((from, to)) = drawn && let Some(loaded) = &mut self.loaded {
                let (from, to) = (u8::from(from), u8::from(to));
                let drawings = loaded.game.drawings.entry(self.current).or_default();
                let existing = drawings.iter().position(|d| (d.0, d.1) == (from, to));
                match existing.map(|i| drawings.remove(i)) {
                    Some(old) if old.2 == brush => {}
                    _ => drawings.push((from, to, brush)),
                }
                if drawings.is_empty() { loaded.game.drawings.remove(&self.current); }
                self.dirty = true;
            }
            // Returns the arrow's tail and the base of its head, for placing a label between them.
            let arrow_between = |from: Square, to: Square, color: Color32, head: f32, width: f32| {
                paint_arrow(painter, center(from), center(to), color, head, width, cell * 0.2)
            };
            let arrow = |movement: Move, color: Color32, head: f32, width: f32| {
                arrow_between(movement.from().unwrap_or(movement.to()), move_destination(movement), color, head, width)
            };
            // Game review verdict on the move just played; for a poor move, also the move the engine preferred.
            let verdict = self.verdict();
            if let Some((quality, _, Some(suggested))) = verdict
                && matches!(quality, engine::Quality::Inaccuracy | engine::Quality::Mistake | engine::Quality::Blunder)
            {
                // Deep green keeps the review arrow visible on both squares.
                arrow(suggested, Color32::from_rgba_unmultiplied(CLOTH.r(), CLOTH.g(), CLOTH.b(), 190), cell * 0.32, cell * 0.11);
            }
            // Where the line branches, an arrow for each next move: the continuation bolder, alternatives fainter.
            let children = &replay.nodes[self.current].children;
            if children.len() > 1 && self.play.is_none() && let Some(before) = &replay.nodes[self.current].position {
                let mut numbers = vec![];
                for (i, &child) in children.iter().enumerate().rev() {
                    let Some(movement) = parse_san(before, &replay.nodes[child].san) else { continue };
                    let (alpha, head, width) = if i == 0 { (200, cell * 0.36, cell * 0.13) } else { (130, cell * 0.3, cell * 0.1) };
                    let (start, base) = arrow(movement, Color32::from_rgba_unmultiplied(120, 80, 40, alpha), head, width);
                    if i < BRANCH_KEYS.len() {
                        numbers.push((i + 1, start, base));
                    }
                }
                // Each arrow's number just behind its head: that key follows it. After all the arrows, so none is covered.
                let radius = cell * 0.15;
                for (number, start, base) in numbers {
                    let at = base - (base - start).normalized() * radius;
                    painter.circle(at, radius, Color32::from_rgb(120, 80, 40), egui::Stroke::new(1.5_f32, Color32::from_rgb(251, 246, 239)));
                    painter.text(at, egui::Align2::CENTER_CENTER, number.to_string(), desk_bold((cell * 0.2).clamp(10.0, 15.0)), Color32::WHITE);
                }
            }
            // Move practice: the student's next move, when it is new to them.
            if let Some(hint) = self.play.as_ref().and_then(|p| p.practice.as_ref()).and_then(Practice::hint) {
                arrow(hint, Color32::from_rgba_unmultiplied(CLOTH.r(), CLOTH.g(), CLOTH.b(), 200), cell * 0.36, cell * 0.14);
            }
            // Engine lines as arrows over the pieces, weakest first so the best sits on top.
            // The legality check guards a stale evaluation.
            for line in self.lines.iter().rev().filter(|_| self.play.is_none()) {
                let Some(best) = line.best.filter(|m| legal.contains(m)) else { continue };
                let top = line.multipv == 1;
                let (head, width) = if top { (cell * 0.4, cell * 0.16) } else { (cell * 0.32, cell * 0.11) };
                // Blue for good lines, red for lines that would be a mistake; the label a shade darker.
                let ([r, g, b], [lr, lg, lb]) = if weak_line(&self.lines, line) { ([206, 17, 30], [140, 15, 25]) } else { ([40, 110, 200], [25, 70, 140]) };
                let color = Color32::from_rgba_unmultiplied(r, g, b, if top { 180 } else { 100 });
                let (start, base) = arrow(best, color, head, width);
                let galley = painter.layout_no_wrap(line.score.clone(), egui::FontId::proportional((cell * 0.2).clamp(10.0, 14.0)), Color32::WHITE);
                let label = egui::Rect::from_center_size(start + (base - start) * 0.5, galley.size() + Vec2::new(8.0, 2.0));
                painter.rect_filled(label, 4, Color32::from_rgba_unmultiplied(lr, lg, lb, if top { 230 } else { 190 }));
                painter.galley(label.min + Vec2::new(4.0, 1.0), galley, Color32::WHITE);
            }
            let saved = self.loaded.as_ref().and_then(|l| l.game.drawings.get(&self.current)).map(|d| d.as_slice()).unwrap_or_default();
            let sketch = sketch.map(|(from, to): (Square, Square)| (u8::from(from), u8::from(to), brush));
            for &(from, to, brush) in saved.iter().chain(sketch.iter()) {
                let (from, to) = (Square::new(from.into()), Square::new(to.into()));
                paint_drawing(painter, center(from), center(to), brush, cell);
            }
            // When the board arrived at this move, so a brilliant or blunder badge animates each time you step onto it.
            let now = ctx.input(|i| i.time);
            let arrived = ctx.data_mut(|d| {
                let seen = d.get_temp_mut_or_insert_with(egui::Id::new("arrived-at-move"), || (usize::MAX, now));
                if seen.0 != self.current {
                    *seen = (self.current, now);
                }
                seen.1
            });
            if let Some((quality, square, _)) = verdict {
                let color = quality_style(quality).0;
                let base = cell * 0.13;
                let at = center(square) + Vec2::new(cell * 0.5 - base * 0.9, -cell * 0.5 + base * 0.9);
                let mut radius = base;
                if matches!(quality, engine::Quality::Brilliant | engine::Quality::Blunder) {
                    let t = (now - arrived) as f32;
                    if t < 1.2 {
                        ctx.request_repaint();
                    }
                    // The badge pops in with an overshoot (ease-out-back) while two rings and eight sparks spread and fade.
                    let pop = (t / 0.35).min(1.0) - 1.0;
                    radius *= 1.0 + 2.70158 * pop.powi(3) + 1.70158 * pop.powi(2);
                    for delay in [0.05, 0.25] {
                        let p = ((t - delay) / 0.9).clamp(0.0, 1.0);
                        if p > 0.0 && p < 1.0 {
                            painter.circle_stroke(at, base * (1.0 + 3.0 * p), egui::Stroke::new(cell * 0.05 * (1.0 - p), color.gamma_multiply(1.0 - p)));
                        }
                    }
                    let p = (t / 0.8).clamp(0.0, 1.0);
                    if p < 1.0 {
                        let out = 1.0 - (1.0 - p).powi(3);
                        for i in 0..8 {
                            let dir = Vec2::angled(std::f32::consts::TAU * i as f32 / 8.0 + 0.4);
                            painter.circle_filled(at + dir * base * (1.3 + 3.2 * out), base * 0.18 * (1.0 - p), color.gamma_multiply(1.0 - p * p));
                        }
                    }
                }
                paint_badge(painter, at, radius, quality);
            }
            if let Some(piece) = dragged && let Some(p) = ctx.pointer_interact_pos() {
                draw_piece(piece, p);
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            }
            ui.add_space(8.0);
            // Controls line up under the board's left edge.
            let below = egui::Rect::from_min_max(egui::pos2(cover.left(), ui.cursor().top()), ui.max_rect().max);
            let practising = self.play.as_ref().is_some_and(|p| p.practice.is_some());
            let mut flip = false;
            ui.scope_builder(egui::UiBuilder::new().max_rect(below), |ui| {
            let line = replay.line(self.current);
            let last = *line.last().unwrap();
            let parent = replay.nodes[self.current].parent;
            let next = replay.next(self.current);
            let move_number = replay.nodes[self.current].ply;
            let line_length = replay.nodes[last].ply;
            let fen = Fen::from_position(pos,EnPassantMode::Legal).to_string();
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!practising, |ui| {
                if ui.add_enabled(self.current>0,egui::Button::new("|←")).on_hover_text("Starting position · Home").clicked() { self.current=0; }
                if ui.add_enabled(parent.is_some(),egui::Button::new("←")).on_hover_text("Previous move · Left arrow").clicked() { self.current=step_back(replay, self.current, self.play.as_ref().filter(|p| p.train.is_none()).map(|p| p.settings.human)); }
                ui.label(format!("{move_number} / {line_length}"));
                if ui.add_enabled(next.is_some(),egui::Button::new("→")).on_hover_text("Next move · Right arrow").clicked() { self.current=next.unwrap_or(self.current); }
                if ui.add_enabled(self.current!=last,egui::Button::new("→|")).on_hover_text("Last position · End").clicked() { self.current=last; }
                });
                // After the controls: `self.flip()` would clash with the borrowed replay.
                flip = ui.button("Flip").on_hover_text("Flip the board · F").clicked();
                if keyed(ui.button("Copy FEN"), CMD_SHIFT, egui::Key::F, &fen) {
                    ctx.copy_text(fen.clone());
                    self.status = ("Position copied".into(), Instant::now());
                }
            });
            if fullscreen || !self.shown[GRAPH] { return; }
            // Evaluation graph from the game review: ivory rises with White's advantage, like the bar beside the board.
            let points: Vec<(usize, f32, String, engine::Quality)> = self.loaded.as_ref().and_then(|l| l.game.review.as_ref())
                .map(|review| review.moves.iter().filter_map(|m| {
                    let (share, label) = evaluation_bar_value(replay.nodes.get(m.node)?.position.as_ref()?, Some(&m.score))?;
                    Some((m.node, share, label, m.quality))
                }).collect())
                .unwrap_or_default();
            if points.is_empty() {
                if self.play.is_none() { ui.small("Run a game review to see the evaluation graph."); }
            } else {
                ui.add_space(6.0);
                let (graph, response) = ui.allocate_exact_size(Vec2::new(cover.width(), 80.0), egui::Sense::click());
                response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "Evaluation graph. Click to jump to a move."));
                let painter = ui.painter_at(graph);
                let span = (points.len() as f32 - 1.0).max(1.0);
                let at = |i: usize| egui::pos2(graph.left() + graph.width() * i as f32 / span, graph.bottom() - graph.height() * points[i].1);
                painter.rect_filled(graph, 0, Color32::from_rgb(44, 44, 40));
                for i in 1..points.len() {
                    let (a, b) = (at(i - 1), at(i));
                    painter.add(egui::Shape::convex_polygon(vec![egui::pos2(a.x, graph.bottom()), a, b, egui::pos2(b.x, graph.bottom())], IVORY, egui::Stroke::NONE));
                }
                painter.hline(graph.x_range(), graph.center().y, egui::Stroke::new(1.0_f32, Color32::from_rgb(150, 150, 145)));
                painter.add(egui::Shape::line((0..points.len()).map(at).collect(), egui::Stroke::new(1.5_f32, RIBBON)));
                for (i, point) in points.iter().enumerate() {
                    if matches!(point.3, engine::Quality::Inaccuracy | engine::Quality::Mistake | engine::Quality::Blunder) {
                        painter.circle(at(i), 3.0, quality_style(point.3).0, egui::Stroke::new(1.0_f32, IVORY));
                    }
                }
                if let Some(i) = points.iter().position(|p| p.0 == self.current) {
                    painter.vline(at(i).x, graph.y_range(), egui::Stroke::new(1.0_f32, RIBBON));
                }
                let hovered = response.hover_pos().map(|p| (((p.x - graph.left()) / graph.width() * span).round().max(0.0) as usize).min(points.len() - 1));
                if let Some(i) = hovered {
                    painter.circle_filled(at(i), 4.5, RIBBON);
                    let (id, _, label, quality) = &points[i];
                    let text = format!("{} [{}]\nAdvantage: {label}", replay.label(*id), quality.label());
                    if response.on_hover_text_at_pointer(text).clicked() { self.current = *id; }
                }
                ui.painter().rect_stroke(graph, 0, egui::Stroke::new(1.0_f32, BEVEL), egui::StrokeKind::Outside);
            }
            });
            if let Some(square) = clicked && can_move {
                if let Some(from) = self.selected_square {
                    let candidates: Vec<_> = legal.iter().copied().filter(|m| m.from() == Some(from) && move_destination(*m) == square).collect();
                    if candidates.len() == 1 { self.dropped = drop; self.play(candidates[0]); }
                    else if candidates.len() > 1 { self.promotion = candidates; }
                    else { self.selected_square = (square != from && pos.board().piece_at(square).is_some_and(|p| p.color == pos.turn())).then_some(square); }
                } else {
                    self.selected_square = pos.board().piece_at(square).filter(|p| p.color == pos.turn()).map(|_| square);
                }
            }
            if flip {
                self.flip();
            }
        });
    }
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.events();
        if self.gif.as_ref().is_some_and(|job| job.is_finished()) {
            match self.gif.take().unwrap().join() {
                Ok(Ok((name, gif))) => match copy_gif(&name, &gif) {
                    Ok(()) => self.status = (format!("GIF copied to the clipboard ({:.1} MB).", gif.len() as f64 / 1e6), Instant::now()),
                    Err(e) => self.error = Some(format!("Could not copy the GIF: {e}")),
                },
                Ok(Err(e)) => self.error = Some(format!("Could not make the GIF: {e}")),
                Err(_) => self.error = Some("Making the GIF failed.".into()),
            }
        }
        let picked = self.menu_bar.as_ref().and_then(|m| m.target.ivars().1.take());
        if let Some(theme) = Theme::ALL.into_iter().find(|theme| picked == Some(THEMES + *theme as isize)) {
            if self.board_art.theme != theme {
                self.board_art = BoardArt::load(ctx, theme, &self.bookcloth);
            }
            // SAFETY: NSString is a property-list type supported by NSUserDefaults.
            unsafe {
                NSUserDefaults::standardUserDefaults()
                    .setObject_forKey(Some(&NSString::from_str(theme.title())), ns_string!("Theme"));
            }
        } else if let Some(font) = Font::ALL.into_iter().find(|f| picked == Some(FONTS + *f as isize)) {
            if self.font != font {
                font.apply(ctx);
                self.font = font;
            }
            // SAFETY: NSString is a property-list type supported by NSUserDefaults.
            unsafe {
                NSUserDefaults::standardUserDefaults()
                    .setObject_forKey(Some(&NSString::from_str(font.title())), ns_string!("Font"));
            }
        } else if let Some(tag) = picked && (VIEW..VIEW + PANELS.len() as isize).contains(&tag) {
            self.shown[(tag - VIEW) as usize] ^= true;
            let hidden = self.shown.iter().enumerate().filter(|(_, on)| !**on).map(|(i, _)| 1 << i).sum();
            NSUserDefaults::standardUserDefaults().setInteger_forKey(hidden, ns_string!("HiddenPanels"));
        } else if let Some(tag) = picked
            && self.file_item_enabled(ctx, tag)
        {
            if tag == IMPORT {
                self.choose_import(ctx);
            } else if tag == COPY_IMAGE {
                self.board_image = true;
            } else {
                self.export(tag == EXPORT_GAME);
            }
        }
        if let Some(menu) = &self.menu_bar {
            for item in &menu.items {
                item.setEnabled(self.file_item_enabled(ctx, item.tag()));
            }
            for (item, &shown) in menu.panels.iter().zip(&self.shown) {
                item.setState(if shown { NSControlStateValueOn } else { NSControlStateValueOff });
            }
            for (item, theme) in menu.themes.iter().zip(Theme::ALL) {
                item.setState(if self.board_art.theme == theme { NSControlStateValueOn } else { NSControlStateValueOff });
            }
            for (item, font) in menu.fonts.iter().zip(Font::ALL) {
                item.setState(if self.font == font { NSControlStateValueOn } else { NSControlStateValueOff });
            }
        }
        if self
            .search_due
            .is_some_and(|t| t.elapsed() > Duration::from_millis(250))
        {
            self.refresh(true);
        }
        if self.search_due.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if ctx.input(|i| i.viewport().close_requested())
            && (!self.leave(Leave::Close) || self.importing || self.exporting)
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.importing {
                self.cancel.store(true, Ordering::Relaxed);
                self.status = ("Finishing current import batch. Close again when complete.".into(), Instant::now());
            }
            if self.exporting {
                self.status = ("Finishing export. Close again when complete.".into(), Instant::now());
            }
        } else if ctx.input(|i| i.viewport().close_requested()) && self.relaunch {
            // Saved above, so the new app can open its library; CHESSLIB_DB would override the chosen folder.
            let spawned = std::env::current_exe()
                .and_then(|exe| std::process::Command::new(exe).env_remove("CHESSLIB_DB").spawn());
            if let Err(e) = spawned {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.relaunch = false;
                self.error = Some(format!("The library folder is saved, but ChessLib could not restart: {e}. Quit and open it again."));
            }
        }
        let jump_opened = self.board_editor.is_none() && !self.engine_settings_open && self.play.is_none() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::P));
        if self.board_editor.is_none() && !self.engine_settings_open && self.play.is_none() && ctx.input_mut(|i| !i.modifiers.shift && i.consume_key(egui::Modifiers::COMMAND, egui::Key::N)) {
            self.new_board();
        }
        if self.board_editor.is_none() && !self.engine_settings_open && ctx.input_mut(|i| !i.modifiers.shift && i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
            self.save();
        }
        if jump_opened {
            self.jump = Some((String::new(), library::jump(&self.db, "").unwrap_or_default(), 0));
        }
        let plain = |key| ctx.input(|i| i.modifiers.is_none() && i.key_pressed(key));
        if self.board_editor.is_none() && !self.engine_settings_open && !ctx.wants_keyboard_input() {
            if plain(egui::Key::F) {
                self.flip();
            }
            if plain(egui::Key::P) && self.play.is_none() && self.play_setup.is_none() && (self.engine_path.is_some() || self.lc0.is_some()) {
                self.play_setup = Some(NEW_PLAY);
            }
            self.follow_branch_key(ctx);
            if plain(egui::Key::T) && self.replay.is_some() && self.play.is_none() {
                self.line_tree = Some(false);
            }
            if plain(egui::Key::L) && self.engine_path.is_some() {
                self.continuous = !self.continuous;
                self.analysis = None;
                self.lines.clear();
                self.analysis_error = None;
                self.analysis_done = false;
            }
            // Space plays the engine's top move, like "Play best", while analysis runs outside play/training.
            if plain(egui::Key::Space)
                && self.play.is_none()
                && self.analysis.is_some()
                && !self.loading
                && let Some(best) = self.lines.first().and_then(|e| e.best)
            {
                self.play(best);
            }
        }
        // Practice moves the board itself, so stepping through it is off.
        if self.board_editor.is_none() && !self.engine_settings_open && !ctx.wants_keyboard_input() && !self.practising()
            && let Some(replay) = &self.replay
        {
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                self.current = replay.next(self.current).unwrap_or(self.current);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                self.current = step_back(replay, self.current, self.play.as_ref().filter(|p| p.train.is_none()).map(|p| p.settings.human));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Home) || i.key_pressed(egui::Key::ArrowUp)) {
                self.current = 0;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::End) || i.key_pressed(egui::Key::ArrowDown)) {
                self.current = *replay.line(self.current).last().unwrap();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.selected_square = None;
                self.promotion.clear();
            }
        }
        self.position_changed();
        let drops = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect::<Vec<_>>()
        });
        if self.board_editor.is_none() && !self.engine_settings_open && !drops.is_empty() {
            self.import_files(drops, ctx);
        }
        // ⌘V outside a text field imports pasted PGN or FEN (a FEN on the analysis board sets it up instead); the importer reads files, so stage it in one.
        let pasted = if self.board_editor.is_some() || self.engine_settings_open || ctx.wants_keyboard_input() || self.importing { None } else {
            ctx.input(|i| i.events.iter().find_map(|e| match e {
                egui::Event::Paste(text) if !text.trim().is_empty() => Some(text.clone()),
                _ => None,
            }))
        };
        if let Some(text) = pasted {
            let on_board = self.play.is_none() && self.loaded.as_ref().is_some_and(|l| l.id < 0);
            match text.trim().parse::<Fen>() {
                _ if let Some(id) = lichess_id(&text) => self.import_lichess(id, ctx),
                _ if text.trim().starts_with("http") => self.error = Some("Only lichess game links can be imported.".into()),
                // On the analysis board a FEN sets up the position; save it from there if it is worth keeping.
                Ok(fen) if on_board => match fen.into_position(shakmaty::CastlingMode::Standard) {
                    Ok(position) => self.show_analysis_board(Some(&position)),
                    Err(e) => self.error = Some(format!("That FEN is not a legal position: {e}")),
                },
                _ => {
                    let path = std::env::temp_dir().join("chesslib-paste.pgn");
                    match std::fs::write(&path, pasted_pgn(text)) { Ok(()) => self.import_files(vec![path], ctx), Err(e) => self.error = Some(e.to_string()) }
                }
           }
        }
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        if !fullscreen {
            self.workspace_chrome(ctx);
        }
        if self.loaded.is_none() && self.play.is_none() {
            self.show_analysis_board(None);
        }
        // Play and practice are run from the desk, so it stays while they last.
        if self.play.is_some() || !fullscreen && self.shown[DESK] {
            self.notebook(ctx, fullscreen);
        } else {
            self.background_engine(ctx);
        }
        self.position_changed();
        self.board(ctx, fullscreen);
        self.position_changed();
        self.edit_board(ctx);
        // Esc cancels the dialogs drawn as windows; egui's modals close on it by themselves.
        let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if let Some(settings) = &mut self.play_setup {
            let (mut start, mut cancel) = (false, false);
            egui::Window::new("Play vs computer")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut settings.human, Color::White, "As White");
                        ui.selectable_value(&mut settings.human, Color::Black, "As Black");
                    });
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut settings.maia, false, "Stockfish");
                        ui.selectable_value(&mut settings.maia, true, "Maia");
                    });
                    let ready = if settings.maia {
                        ui.add(egui::Slider::new(&mut settings.rating, 1100..=1900).step_by(100.0).text("Maia rating"));
                        ui.small("Maia plays the move a human of this rating would.");
                        if self.lc0.is_none() {
                            ui.colored_label(Color32::DARK_RED, "Maia runs on lc0: brew install lc0");
                        }
                        self.lc0.is_some()
                    } else {
                        ui.add(egui::Slider::new(&mut settings.level, 0..=20).text("Stockfish level"));
                        self.engine_path.is_some()
                    };
                    ui.checkbox(&mut settings.show_evaluation, "Show evaluation");
                    if self.replay.is_some() {
                        ui.small("Starts from the position on the board.");
                    }
                    ui.horizontal(|ui| {
                        start = ui
                            .add_enabled(ready, egui::Button::new(RichText::new("Start").color(Color32::WHITE)).fill(RIBBON).stroke(egui::Stroke::new(1.0_f32, RIBBON_LIGHT)))
                            .clicked();
                        cancel = ui.button("Cancel").clicked();
                    });
                });
            if start {
                let settings = *settings;
                self.play_setup = None;
                self.start_play(settings);
            } else if cancel || escape {
                self.play_setup = None;
            }
        }
        if self.train_setup {
            let (mut start, mut cancel) = (false, false);
            egui::Window::new("Train on mistakes")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label("Puzzles from blunders in every game you have reviewed.");
                    ui.horizontal(|ui| {
                        ui.label("Player");
                        let field = ui.add(egui::TextEdit::singleline(&mut self.train_player).hint_text("Both sides").desired_width(220.0));
                        start = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    });
                    ui.small("Only moves by a player whose name contains these words.");
                    ui.horizontal(|ui| {
                        start |= ui
                            .add(egui::Button::new(RichText::new("Start").color(Color32::WHITE)).fill(RIBBON).stroke(egui::Stroke::new(1.0_f32, RIBBON_LIGHT)))
                            .clicked();
                        cancel = ui.button("Cancel").clicked();
                    });
                });
            if start {
                self.train_setup = false;
                self.start_training(None);
            } else if cancel || escape {
                self.train_setup = false;
            }
        }
        if let Some(key) = self.practice_setup.as_ref().and_then(|s| Some((s.student?, self.flipped)))
            && self.practice_setup.as_ref().is_some_and(|s| s.summary.as_ref().is_none_or(|(k, _)| *k != key))
        {
            let summary = self.practice_summary(key.0);
            if let Some(setup) = &mut self.practice_setup {
                setup.summary = Some((key, summary));
            }
        }
        let side = if self.practice_color() == Color::White { "White" } else { "Black" };
        if let Some(setup) = &mut self.practice_setup {
            let (mut start, mut cancel, mut add, mut erase) = (false, false, false, false);
            egui::Window::new("Move practice")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_width(360.0);
                    ui.label(format!("The student plays {side}'s moves in this game's lines from memory; the other side is played for them."));
                    ui.small("Flip the board (F) to practise the other side.");
                    ui.horizontal(|ui| {
                        ui.label("Student");
                        let chosen = setup.students.iter().find(|s| Some(s.0) == setup.student).map_or("Choose a student", |s| s.1.as_str());
                        egui::ComboBox::from_id_salt("practice-student").width(220.0).selected_text(chosen).show_ui(ui, |ui| {
                            for (id, name) in &setup.students {
                                ui.selectable_value(&mut setup.student, Some(*id), name);
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        let field = ui.add(egui::TextEdit::singleline(&mut setup.name).hint_text("New student's name").desired_width(220.0));
                        if setup.students.is_empty() && setup.name.is_empty() {
                            field.request_focus();
                        }
                        add = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        add |= ui.add_enabled(!setup.name.trim().is_empty(), egui::Button::new("+ Add")).clicked();
                    });
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut setup.most_missed, false, "All lines");
                        ui.selectable_value(&mut setup.most_missed, true, "Most missed");
                    });
                    ui.small(if setup.most_missed {
                        "Only the lines with a move the student missed before, the move missed most first."
                    } else {
                        "Every line with a move due, or every line when nothing is due."
                    });
                    if let Some((_, summary)) = setup.summary.as_ref().filter(|_| setup.student.is_some()) {
                        ui.label(summary);
                        if setup.erase {
                            let name = setup.students.iter().find(|s| Some(s.0) == setup.student).map_or("", |s| s.1.as_str());
                            ui.label(format!("Erase {name}'s {side} progress in this game? Moves it shares with other games are erased there too."));
                            ui.horizontal(|ui| {
                                erase = ui.button("Erase").clicked();
                                setup.erase = !erase && !ui.button("Keep").clicked();
                            });
                        } else {
                            setup.erase = ui.button("Erase progress…").clicked();
                        }
                    }
                    ui.horizontal(|ui| {
                        start = ui
                            .add_enabled(setup.student.is_some(), egui::Button::new(RichText::new("Start").color(Color32::WHITE)).fill(RIBBON).stroke(egui::Stroke::new(1.0_f32, RIBBON_LIGHT)))
                            .clicked();
                        cancel = ui.button("Cancel").clicked();
                    });
                });
            let name = setup.name.trim().to_owned();
            if add && !name.is_empty() {
                match library::add_student(&self.db, &name).and_then(|id| Ok((id, library::students(&self.db)?))) {
                    Ok((id, students)) => {
                        setup.students = students;
                        setup.student = Some(id);
                        setup.name.clear();
                    }
                    Err(e) => self.error = Some(format!("Could not add the student: {e}")),
                }
            } else if erase && let Some(student) = setup.student {
                let color = if self.flipped { Color::Black } else { Color::White };
                let keys: Vec<_> = self.replay.as_ref().map(|r| practice::cards(r, color).into_iter().flatten().collect()).unwrap_or_default();
                setup.summary = None;
                if let Err(e) = library::erase_practice(&self.db, student, &keys) {
                    self.error = Some(format!("Could not erase the progress: {e}"));
                }
            } else if start && let Some(student) = setup.student {
                let most_missed = setup.most_missed;
                self.practice_setup = None;
                NSUserDefaults::standardUserDefaults().setInteger_forKey(student as isize, ns_string!("PracticeStudent"));
                self.start_practice(student, most_missed);
            } else if cancel || escape {
                self.practice_setup = None;
            }
        }
        self.engine_settings(ctx);
        self.board_image_dialog(ctx);
        self.line_tree(ctx);
        if let Some((edit, mut name)) = self.folder_edit.take() {
            let (mut save, mut cancel) = (false, false);
            let modal = egui::Modal::new(egui::Id::new("folder")).show(ctx, |ui| {
                ui.set_width(340.0);
                ui.heading(match edit {
                    FolderEdit::New(None) => "New folder",
                    FolderEdit::New(Some(_)) => "New subfolder",
                    FolderEdit::Rename(_) => "Rename folder",
                });
                let field = ui.add(egui::TextEdit::singleline(&mut name).hint_text("Folder name").desired_width(f32::INFINITY));
                field.request_focus();
                save = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    save |= ui.add_enabled(!name.trim().is_empty(), egui::Button::new("Save").fill(GREEN)).clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            });
            // Trim only on save; trimming while typing would swallow each space as it is typed.
            let trimmed = name.trim();
            if save && !trimmed.is_empty() {
                let name = trimmed.to_owned();
                let result = match edit {
                    FolderEdit::New(parent) => library::create_folder(&self.db, parent, &name).map(|_| {
                        // Open the parent so the new folder shows.
                        if let Some(parent) = parent { self.collapsed.remove(&parent); }
                    }),
                    FolderEdit::Rename(id) => library::rename_folder(&self.db, id, &name),
                };
                if let Err(e) = result {
                    self.error = Some(format!("Could not save the folder: {e}"));
                }
                self.refresh(false);
            } else if !cancel && !modal.should_close() {
                self.folder_edit = Some((edit, name));
            }
        }
        if let Some((id, title)) = &self.delete_game {
            let (id, mut delete, mut cancel) = (*id, false, false);
            let modal = egui::Modal::new(egui::Id::new("delete")).show(ctx, |ui| {
                ui.set_width(380.0);
                ui.heading("Delete game?");
                ui.label(RichText::new(title).strong());
                ui.label("Its notes and analysis are deleted too. This cannot be undone.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    delete = ui
                        .add(egui::Button::new(RichText::new("Delete").color(Color32::WHITE)).fill(RIBBON).stroke(egui::Stroke::new(1.0_f32, RIBBON_LIGHT)))
                        .clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            });
            if delete {
                self.delete(id);
            }
            if delete || cancel || modal.should_close() {
                self.delete_game = None;
            }
        }
        if let Some(id) = self.delete_from {
            // The move, how many moves follow it, and whether they include the game's own.
            let question = self.replay.as_ref().filter(|r| id < r.nodes.len()).map(|r| {
                let (mut after, mut stack) = (0, r.nodes[id].children.clone());
                while let Some(n) = stack.pop() {
                    after += 1;
                    stack.extend(&r.nodes[n].children);
                }
                (r.label(id), after, r.in_game(id))
            });
            let (mut delete, mut cancel) = (false, question.is_none());
            if let Some((label, after, in_game)) = question {
                let undo = self.play.is_none() && self.loaded.as_ref().is_some_and(|l| l.id >= 0);
                let modal = egui::Modal::new(egui::Id::new("delete-from")).show(ctx, |ui| {
                    ui.set_width(380.0);
                    ui.heading(format!("Delete from {label}?"));
                    ui.label(match after {
                        0 => "This move is removed, with its note, marks and arrows.".to_owned(),
                        1 => "This move and the one after it are removed, with their notes, marks and arrows.".to_owned(),
                        n => format!("This move and the {n} after it are removed, with their notes, marks and arrows."),
                    });
                    if in_game {
                        ui.label("These are the game's own moves; a game review is dropped.");
                    }
                    if undo {
                        ui.small("Discard brings them back until you save.");
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        delete = ui
                            .add(egui::Button::new(RichText::new("Delete").color(Color32::WHITE)).fill(RIBBON).stroke(egui::Stroke::new(1.0_f32, RIBBON_LIGHT)))
                            .clicked();
                        cancel = ui.button("Cancel").clicked();
                    });
                });
                cancel |= modal.should_close();
            }
            if delete && let (Some(loaded), Some(replay)) = (&mut self.loaded, &self.replay) {
                self.current = loaded.game.delete_line(replay, &mut loaded.notes, id).unwrap_or(0);
                // Nodes renumber, so rebuild the tree and keep the board from gliding from the old number.
                self.replay = loaded.game.replay().ok();
                self.scrolled_node = None;
                self.folded.clear();
                self.board_position = Some((loaded.id, self.current));
                self.dirty = true;
            }
            if delete || cancel {
                self.delete_from = None;
            }
        }
        if let Some(then) = self.leaving {
            let (mut save, mut discard, mut cancel) = (false, false, false);
            let modal = egui::Modal::new(egui::Id::new("unsaved")).show(ctx, |ui| {
                ui.set_width(380.0);
                ui.heading("Save changes to this game?");
                ui.label("Your moves, lines and notes since the last save will be lost if you don't save them.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    save = ui.add(egui::Button::new(RichText::new("Save").color(Color32::WHITE)).fill(GREEN)).clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Enter));
                    discard = ui.button("Discard").clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            });
            if discard {
                self.discard();
            }
            // A failed save keeps the edits and the dialog closes with its error shown.
            if (save && self.save()) || discard {
                self.leaving = None;
                match then {
                    Leave::Select(id) => self.select(id),
                    Leave::NewBoard => self.new_board(),
                    Leave::Play(settings) => self.start_play(settings),
                    Leave::Train(game) => self.start_training(game),
                    Leave::Practice(student, most_missed) => self.start_practice(student, most_missed),
                    Leave::Export(current) => self.export(current),
                    Leave::LibraryFolder => self.choose_library_folder(ctx),
                    Leave::Close => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                }
            } else if save || cancel || modal.should_close() {
                self.leaving = None;
            }
        }
        if let Some((query, rows, highlight)) = &mut self.jump {
            let (mut open, mut close) = (None, false);
            let modal = egui::Modal::new(egui::Id::new("jump")).show(ctx, |ui| {
                ui.set_width(460.0_f32.min(ctx.content_rect().width() - 32.0));
                ui.heading("Jump to game");
                // Take the arrows and Return before the text field moves its cursor on them.
                let (up, down, enter) = ui.input_mut(|i| {
                    (
                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                    )
                });
                let field = ui.add(
                    egui::TextEdit::singleline(query)
                        .hint_text("Players, e.g. Gri Pla")
                        .desired_width(f32::INFINITY),
                );
                field.request_focus();
                let query_changed = field.changed();
                if query_changed {
                    // shortcut: queries on the UI thread (~40 ms worst case at 100k games); move to the worker if libraries grow far past that.
                    match library::jump(&self.db, query) {
                        Ok(found) => *rows = found,
                        Err(e) => self.error = Some(format!("Could not search library: {e}")),
                    }
                    *highlight = 0;
                }
                if down {
                    *highlight = (*highlight + 1).min(rows.len().saturating_sub(1));
                }
                if up {
                    *highlight = highlight.saturating_sub(1);
                }
                if enter {
                    open = rows.get(*highlight).map(|r| r.id);
                }
                ui.add_space(6.0);
                if rows.is_empty() {
                    ui.label("No matching games.");
                }
                // The modal's layout starts at its previous height, which may fit only one result.
                let mut results_rect = ui.available_rect_before_wrap();
                results_rect.max.y = results_rect.min.y + (ctx.content_rect().height() - 120.0).clamp(80.0, 500.0);
                ui.scope_builder(egui::UiBuilder::new().max_rect(results_rect), |ui| {
                    let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, true]);
                    if jump_opened || query_changed {
                        scroll = scroll.vertical_scroll_offset(0.0);
                    }
                    scroll.show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for (i, row) in rows.iter().enumerate() {
                            let selected = i == *highlight;
                            let response = jump_card(ui, row, selected);
                            if selected && (up || down) {
                                response.scroll_to_me(None);
                            }
                            if response.clicked() {
                                open = Some(row.id);
                            }
                        }
                    });
                });
                close = ui.input(|i| i.key_pressed(egui::Key::Escape));
            });
            if let Some(id) = open {
                self.jump = None;
                self.select(id);
            } else if close || modal.should_close() {
                self.jump = None;
            }
        }
        if self.details.is_none() && !self.missing.is_empty() {
            let id = self.missing.remove(0);
            self.edit_details(id, false);
        }
        if let Some((loaded, fields, editing)) = &mut self.details {
            let editing = *editing;
            let (mut save, mut skip, mut skip_all) = (false, false, false);
            let modal = egui::Modal::new(egui::Id::new("details")).show(ctx, |ui| {
                ui.set_width(420.0);
                ui.heading(if editing { "Edit game" } else { "Missing game details" });
                ui.label(loaded.game.tag("Result"));
                if !editing && !self.missing.is_empty() {
                    ui.small(format!("{} more imported games need details after this one.", self.missing.len()));
                }
                ui.add_space(8.0);
                egui::Grid::new("details_grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    for (field, (label, hint)) in fields.iter_mut().zip([("Title", "Optional, e.g. Bird trap line"), ("White", "Player name"), ("Black", "Player name"), ("Event", "Tournament or match"), ("Date", "YYYY.MM.DD")]) {
                        ui.label(label);
                        ui.add(egui::TextEdit::singleline(field).hint_text(hint).desired_width(280.0));
                        ui.end_row();
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    save = ui.button("Save").clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter));
                    skip = ui.button(if editing { "Cancel" } else { "Skip" }).clicked();
                    skip_all = !editing && !self.missing.is_empty() && ui.button("Skip all").clicked();
                });
            });
            if save {
                for (key, value) in ["Title", "White", "Black", "Event", "Date"].into_iter().zip(fields.iter()) {
                    loaded.game.set_header(key, value);
                }
                match library::save(&self.db, loaded) {
                    Ok(()) => {
                        // The editor may hold this game too; keep its next save from restoring the old tags.
                        if let Some(open) = &mut self.loaded
                            && open.id == loaded.id
                        {
                            open.game.tags = loaded.game.tags.clone();
                        }
                        self.refresh(false);
                    }
                    Err(e) => self.error = Some(format!("Could not save game details: {e}")),
                }
            }
            if skip_all {
                self.missing.clear();
            }
            if save || skip || skip_all || modal.should_close() {
                self.details = None;
            }
        }
        if !self.promotion.is_empty() {
            egui::Window::new("Promote pawn")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label("Choose a promotion piece");
                    ui.horizontal(|ui| {
                        for movement in self.promotion.clone() {
                            let label = match movement.promotion() {
                                Some(Role::Queen) => "Queen",
                                Some(Role::Rook) => "Rook",
                                Some(Role::Bishop) => "Bishop",
                                Some(Role::Knight) => "Knight",
                                _ => continue,
                            };
                            if ui.button(label).clicked() {
                                self.play(movement);
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            self.promotion.clear();
                        }
                    });
                });
        }
        if let Some(error) = self.error.clone() {
            egui::Window::new("Needs attention")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_max_width(460.0);
                    ui.label(error);
                    if ui.button("Dismiss").clicked() || escape {
                        self.error = None;
                    }
                });
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BoardSound {
    Placement,
    Capture,
    /// A piece pushed back along the board, for a step back.
    Slide,
}

impl BoardSound {
    fn load(self) -> Option<Retained<NSSound>> {
        let (bytes, volume): (&[u8], _) = match self {
            Self::Placement => (include_bytes!("../assets/piece-placement.mp3"), 1.0),
            Self::Capture => (include_bytes!("../assets/piece-capture.mp3"), 0.5),
            Self::Slide => (include_bytes!("../assets/piece-slide.mp3"), 1.0),
        };
        let sound = NSSound::initWithData(NSSound::alloc(), &NSData::with_bytes(bytes))?;
        sound.setVolume(volume);
        Some(sound)
    }
}

/// The position before `id`; against the computer, back to the player's previous turn so they can play on from it.
fn step_back(replay: &Replay, id: usize, human: Option<Color>) -> usize {
    let mut node = replay.nodes[id].parent.unwrap_or(0);
    while let Some(parent) = replay.nodes[node].parent
        && human.is_some_and(|human| replay.nodes[node].position.as_ref().is_some_and(|p| p.turn() != human))
    {
        node = parent;
    }
    node
}

fn move_sound(replay: &Replay, previous: usize, current: usize) -> Option<BoardSound> {
    if replay.nodes.get(previous).and_then(|n| n.parent) == Some(current) {
        return Some(BoardSound::Slide);
    }
    let node = &replay.nodes[current];
    node.position.as_ref()?;
    if node.parent != Some(previous) {
        return None;
    }
    Some(if node.san.contains('x') {
        BoardSound::Capture
    } else {
        BoardSound::Placement
    })
}

fn evaluation_bar_value(position: &shakmaty::Chess, score: Option<&str>) -> Option<(f32, String)> {
    if let Some(outcome) = position.outcome().known() {
        return Some(match outcome.winner() {
            Some(Color::White) => (1.0, "1-0".into()),
            Some(Color::Black) => (0.0, "0-1".into()),
            None => (0.5, "½".into()),
        });
    }
    let score = score?;
    if let Some(mate) = score.strip_prefix("Mate ") {
        let moves: i32 = mate.parse().ok()?;
        return Some(if moves > 0 {
            (1.0, format!("M{moves}"))
        } else {
            (0.0, format!("-M{}", moves.unsigned_abs()))
        });
    }
    let pawns: f64 = score.parse().ok()?;
    if !pawns.is_finite() {
        return None;
    }
    let share = (1.0 / (1.0 + (-0.368208 * pawns).exp())) as f32;
    Some((
        share,
        if pawns.abs() < 0.05 {
            "0.0".into()
        } else {
            format!("{pawns:+.1}")
        },
    ))
}

/// Paints `rect` as a woven material: the near-white bookcloth grain multiplied by `color`.
/// UVs follow screen position so the grain stays continuous across neighbouring surfaces.
fn material(painter: &egui::Painter, cloth: &egui::TextureHandle, rect: egui::Rect, color: Color32, weave: f32) {
    let uv = egui::Rect::from_min_size((rect.min.to_vec2() / weave).to_pos2(), rect.size() / weave);
    painter.image(cloth.id(), rect, uv, color);
}

/// A study-desk section: rule, bold title, and quiet status on the right.
fn section(ui: &mut egui::Ui, title: impl Into<String>, meta: &str) {
    ui.add_space(6.0);
    ui.separator();
    header(ui, title, meta);
}

fn header(ui: &mut egui::Ui, title: impl Into<String>, meta: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title.into()).font(desk_bold(13.0)));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(meta).size(12.0).color(MUTED));
        });
    });
}

const PRACTICE_BRONZE: Color32 = Color32::from_rgb(151, 92, 40);
const STUDY_PAPER: Color32 = Color32::from_rgb(215, 206, 187);
const STUDY_SHEET: Color32 = Color32::from_rgb(206, 197, 178);
const STUDY_ACTIVE: Color32 = Color32::from_rgb(193, 214, 140);
const DESK_CARD_RULE: Color32 = Color32::from_rgb(231, 219, 206);
const DESK_PROGRESS: Color32 = Color32::from_rgb(190, 132, 72);
const DESK_ACTION_FILL: Color32 = Color32::from_rgb(250, 238, 223);
const DESK_ACTION_STROKE: Color32 = Color32::from_rgb(222, 172, 119);
const PRACTICE_STAT_FILL: Color32 = Color32::from_rgb(249, 243, 236);

fn bookmark_button(ui: &mut egui::Ui, marked: bool, enabled: bool) -> egui::Response {
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(20.0), egui::Sense::click());
        response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, marked, "Bookmark this move"));
        let center = rect.center();
        let points = [(-4.0, -6.0), (4.0, -6.0), (4.0, 6.0), (0.0, 3.5), (-4.0, 6.0)]
            .map(|(x, y)| center + Vec2::new(x, y));
        let color = if enabled { RIBBON } else { MUTED };
        if marked || response.hovered() {
            ui.painter().rect_filled(egui::Rect::from_two_pos(points[0], points[2]), 0, color);
            ui.painter().add(egui::Shape::convex_polygon(vec![points[2], points[3], points[4]], STUDY_PAPER, egui::Stroke::NONE));
        }
        ui.painter().add(egui::Shape::closed_line(points.to_vec(), egui::Stroke::new(1.2_f32, color)));
        if response.has_focus() { ui.painter().rect_stroke(rect, 3, ui.visuals().selection.stroke, egui::StrokeKind::Inside); }
        response.on_hover_text(if marked { "Remove bookmark" } else { "Bookmark this move" })
    }).inner
}

fn continuations(ui: &mut egui::Ui, replay: &Replay, current: usize) -> Option<usize> {
    let moves = &replay.nodes[current].children;
    if moves.len() < 2 { return None; }
    ui.label(RichText::new("Continue with").size(12.0).color(MUTED));
    let mut next = None;
    ui.horizontal_wrapped(|ui| {
        for (i, &id) in moves.iter().enumerate() {
            let node = &replay.nodes[id];
            let mut button = egui::Button::new(RichText::new(&node.san).font(desk_bold(12.5)));
            if i == 0 {
                button = button.fill(LIBRARY_SELECTION).stroke(egui::Stroke::new(1.0_f32, GREEN));
            }
            let response = ui.add_enabled(node.position.is_some(), button);
            let response = if i < BRANCH_KEYS.len() { response.on_hover_text(format!("Key {}", i + 1)) } else { response };
            if response.clicked() {
                next = Some(id);
            }
        }
    });
    next
}

fn notebook_card() -> egui::Frame {
    egui::Frame::new()
        .fill(Color32::from_rgb(251, 246, 239))
        .stroke(egui::Stroke::new(1.0_f32, DESK_CARD_RULE))
        .corner_radius(14)
        .inner_margin(12)
}

fn review_summary(ui: &mut egui::Ui, report: &engine::Report) {
    ui.label(RichText::new("Accuracy").strong()).on_hover_text(
        "Average move accuracy estimated from loss of winning chances. The verdict can change with deeper analysis.",
    );
    ui.columns_const(|columns: &mut [egui::Ui; 2]| {
        for (ui, (side, white, fill)) in columns.iter_mut().zip([
            ("White", true, Color32::from_rgb(250, 241, 225)),
            ("Black", false, Color32::from_rgb(235, 239, 230)),
        ]) {
            egui::Frame::new()
                .fill(fill)
                .corner_radius(9)
                .inner_margin(9)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(RichText::new(side).size(12.0).color(MUTED));
                    let accuracy = report.accuracy(white).map(|value| format!("{value:.1}%"));
                    ui.label(
                        RichText::new(accuracy.as_deref().unwrap_or("—")).font(desk_bold(19.0)),
                    );
                });
        }
    });

    let count_width = (ui.available_width() * 0.20).max(38.0);
    let quality_width = ui.available_width() - 2.0 * count_width - 12.0;
    egui::Grid::new("review-breakdown")
        .spacing([6.0, 5.0])
        .show(ui, |ui| {
            let right = |ui: &mut egui::Ui, text| {
                ui.add_sized(
                    [count_width, 18.0],
                    egui::Label::new(text).halign(egui::Align::RIGHT),
                );
            };
            ui.add_sized(
                [quality_width, 18.0],
                egui::Label::new(RichText::new("Move quality").small().strong())
                    .halign(egui::Align::LEFT),
            );
            right(ui, RichText::new("White").small().color(MUTED));
            right(ui, RichText::new("Black").small().color(MUTED));
            ui.end_row();

            for quality in [
                engine::Quality::Brilliant,
                engine::Quality::Best,
                engine::Quality::Good,
                engine::Quality::Inaccuracy,
                engine::Quality::Mistake,
                engine::Quality::Blunder,
            ] {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(dot.center(), 3.5, quality_style(quality).0);
                    ui.label(RichText::new(quality.label()).size(13.0));
                });
                for white in [true, false] {
                    let count = report.count(white, quality);
                    let value = RichText::new(count.to_string()).size(13.0);
                    right(
                        ui,
                        if count == 0 {
                            value.color(MUTED)
                        } else {
                            value.strong()
                        },
                    );
                }
                ui.end_row();
            }
        });
}

/// Whether an engine line would be a mistake next to the top line.
fn weak_line(lines: &[engine::Evaluation], line: &engine::Evaluation) -> bool {
    // MultiPV ranks lines best first for the side to move, so the gap's size is that side's loss.
    lines.first().is_some_and(|best| (best.white_chance - line.white_chance).abs() >= engine::MISTAKE)
}

fn desk_bold(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name("bold".into()))
}

fn practice_header(ui: &mut egui::Ui, art: &egui::TextureHandle, student: &str) {
    let width = ui.available_width();
    let title_size = if width < 285.0 { 19.0 } else { 23.0 };
    let title_text = RichText::new("Move practice").font(desk_bold(title_size));
    let title_width = ui
        .painter()
        .layout_no_wrap("Move practice".into(), desk_bold(title_size), INK)
        .size()
        .x;
    // Leave room for both icons, the badge padding, and the gaps between items.
    let name_width = (width - 86.0 - title_width).max(26.0).min(width * 0.26);
    let name = egui::WidgetText::from(RichText::new(student).size(12.0)).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        name_width,
        egui::TextStyle::Body,
    );
    let title = egui::WidgetText::from(title_text).into_galley(
        ui,
        Some(egui::TextWrapMode::Wrap),
        width - 86.0 - name.size().x,
        egui::TextStyle::Body,
    );
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (badge, _) = ui.allocate_exact_size(Vec2::splat(34.0), egui::Sense::hover());
        ui.painter().rect(
            badge,
            10,
            Color32::from_rgb(247, 231, 212),
            egui::Stroke::new(1.0_f32, Color32::from_rgb(237, 211, 182)),
            egui::StrokeKind::Inside,
        );
        ui.painter().image(
            art.id(),
            badge.shrink(5.0),
            piece_uv(Piece {
                color: Color::White,
                role: Role::Knight,
            }),
            PRACTICE_BRONZE,
        );
        ui.label(title);

        let badge_width = 35.0 + name.size().x;
        ui.add_space((ui.available_width() - badge_width).max(0.0));
        let (badge, response) =
            ui.allocate_exact_size(Vec2::new(badge_width, 26.0), egui::Sense::hover());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, student));
        if name.elided {
            response.on_hover_text(student);
        }
        let painter = ui.painter();
        painter.rect_filled(badge, 13, Color32::from_rgb(244, 232, 220));
        PracticeIcon::Student.paint(
            painter,
            badge.left_center() + Vec2::new(15.0, 0.0),
            14.0,
            PRACTICE_BRONZE,
        );
        let at = badge.left_center() + Vec2::new(27.0, -name.size().y * 0.5);
        painter.galley(at, name, INK);
    });
}

fn practice_progress(ui: &mut egui::Ui, remaining: usize, total: usize) {
    // Fills left to right as lines are done.
    let done = total.saturating_sub(remaining);
    let fraction = done as f32 / total.max(1) as f32;
    let count = ui.painter().layout_no_wrap(
        format!("{done} / {total}"),
        egui::FontId::proportional(12.0),
        MUTED,
    );
    ui.horizontal(|ui| {
        let width = ui.available_width() - count.size().x - ui.spacing().item_spacing.x;
        let (track, response) =
            ui.allocate_exact_size(Vec2::new(width.max(0.0), 8.0), egui::Sense::hover());
        response.widget_info(|| {
            let mut info = egui::WidgetInfo::labeled(
                egui::WidgetType::ProgressIndicator,
                true,
                format!("{remaining} of {total} lines to go"),
            );
            info.value = Some(fraction as f64 * 100.0);
            info
        });
        ui.painter()
            .rect_filled(track, 4, Color32::from_rgb(238, 228, 216));
        if done > 0 {
            let fill = egui::Rect::from_min_size(
                track.min,
                Vec2::new(track.width() * fraction, track.height()),
            );
            ui.painter()
                .rect_filled(fill, 4, DESK_PROGRESS);
        }
        ui.label(count);
    });
}

fn practice_action(ui: &mut egui::Ui, status: &str, can_show: bool) -> bool {
    let width = ui.available_width();
    let (label, size, sense) = if can_show {
        (
            "Show move",
            if width < 215.0 { 18.0 } else { 22.0 },
            egui::Sense::click(),
        )
    } else {
        (status, 16.0, egui::Sense::hover())
    };
    let painter = ui.painter();
    let title = painter.layout(label.into(), desk_bold(size), INK, width - 88.0);
    let eyebrow = can_show.then(|| {
        painter.layout_no_wrap(status.to_uppercase(), desk_bold(10.0), PRACTICE_BRONZE)
    });
    let text_height = title.size().y + eyebrow.as_ref().map_or(0.0, |row| row.size().y + 3.0);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, (text_height + 22.0).max(64.0)), sense);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            if can_show {
                egui::WidgetType::Button
            } else {
                egui::WidgetType::Label
            },
            true,
            label,
        )
    });
    let (fill, border, icon_fill) = if !can_show {
        (
            Color32::from_rgb(246, 238, 228),
            DESK_CARD_RULE,
            Color32::from_rgb(181, 143, 106),
        )
    } else if response.is_pointer_button_down_on() {
        (
            Color32::from_rgb(239, 215, 187),
            PRACTICE_BRONZE,
            PRACTICE_BRONZE,
        )
    } else if response.hovered() || response.has_focus() {
        (
            Color32::from_rgb(250, 231, 207),
            PRACTICE_BRONZE,
            PRACTICE_BRONZE,
        )
    } else {
        (
            DESK_ACTION_FILL,
            DESK_ACTION_STROKE,
            Color32::from_rgb(167, 107, 54),
        )
    };
    let painter = ui.painter();
    if can_show {
        painter.add(
            egui::Shadow {
                offset: [0, 3],
                blur: 8,
                spread: 0,
                color: Color32::from_rgba_unmultiplied(151, 92, 40, 26),
            }
            .as_shape(rect, 11),
        );
    }
    painter.rect(
        rect,
        11,
        fill,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let icon =
        egui::Rect::from_center_size(rect.left_center() + Vec2::new(29.0, 0.0), Vec2::splat(36.0));
    painter.rect_filled(icon, 8, icon_fill);
    PracticeIcon::Exchange.paint(painter, icon.center(), 25.0, Color32::WHITE);
    let mut at = egui::pos2(icon.right() + 9.0, rect.center().y - text_height * 0.5);
    if let Some(eyebrow) = eyebrow {
        let height = eyebrow.size().y;
        painter.galley(at, eyebrow, PRACTICE_BRONZE);
        at.y += height + 3.0;
    }
    painter.galley(at, title, INK);
    if can_show {
        PracticeIcon::Arrow.paint(
            painter,
            rect.right_center() - Vec2::new(20.0, 0.0),
            19.0,
            PRACTICE_BRONZE,
        );
        keyed(
            response.on_hover_cursor(egui::CursorIcon::PointingHand),
            CMD,
            egui::Key::I,
            "Plays the book move and counts it as a mistake",
        )
    } else {
        false
    }
}

fn practice_stat(
    ui: &mut egui::Ui,
    icon: PracticeIcon,
    label: &str,
    value: String,
    detail: String,
) -> egui::containers::frame::Prepared {
    let mut card = egui::Frame::new()
        .fill(PRACTICE_STAT_FILL)
        .stroke(egui::Stroke::new(1.0_f32, DESK_CARD_RULE))
        .corner_radius(10)
        .inner_margin(10)
        .begin(ui);
    let ui = &mut card.content_ui;
    ui.set_min_width(ui.available_width());
    ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
    ui.horizontal(|ui| {
        icon.show(ui, 16.0, MUTED);
        ui.label(RichText::new(label).size(12.0).color(MUTED));
    });
    ui.label(RichText::new(value).font(desk_bold(17.0)));
    ui.label(RichText::new(detail).size(12.0).color(MUTED));
    card
}

enum PracticeIcon {
    Student,
    Target,
    Exchange,
    Arrow,
    Layers,
    Gamepad,
    Note,
}

impl PracticeIcon {
    fn show(self, ui: &mut egui::Ui, size: f32, color: Color32) {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
        self.paint(ui.painter(), rect.center(), size, color);
    }

    fn paint(self, painter: &egui::Painter, center: egui::Pos2, size: f32, color: Color32) {
        let scale = size / 24.0;
        let point = |x, y| center + Vec2::new(x, y) * scale;
        let stroke = egui::Stroke::new(1.9 * scale, color);
        let path = |points: &[(f32, f32)]| {
            painter.add(egui::Shape::line(
                points.iter().map(|&(x, y)| point(x, y)).collect(),
                stroke,
            ));
        };
        match self {
            Self::Student => {
                painter.circle_stroke(point(0.0, -5.0), 4.0 * scale, stroke);
                path(&[
                    (-9., 9.),
                    (-8., 5.),
                    (-5., 2.),
                    (5., 2.),
                    (8., 5.),
                    (9., 9.),
                    (-9., 9.),
                ]);
            }
            Self::Target => {
                painter.circle_stroke(center, 9.0 * scale, stroke);
                painter.circle_stroke(center, 4.5 * scale, stroke);
                path(&[(0., 0.), (7., -7.), (11., -7.)]);
            }
            Self::Exchange => {
                path(&[(-3., -4.), (8., -4.), (4., -8.)]);
                path(&[(8., -4.), (4., 0.)]);
                path(&[(3., 4.), (-8., 4.), (-4., 0.)]);
                path(&[(-8., 4.), (-4., 8.)]);
            }
            Self::Arrow => {
                path(&[(-9., 0.), (8., 0.), (2., -6.)]);
                path(&[(8., 0.), (2., 6.)]);
            }
            Self::Layers => {
                path(&[(-10., -4.), (0., -9.), (10., -4.), (0., 1.), (-10., -4.)]);
                path(&[(-10., 0.), (0., 5.), (10., 0.)]);
                path(&[(-10., 4.), (0., 9.), (10., 4.)]);
            }
            Self::Gamepad => {
                path(&[
                    (-6., -6.),
                    (6., -6.),
                    (9., -4.),
                    (11., 4.),
                    (10., 7.),
                    (7., 7.),
                    (4., 3.),
                    (-4., 3.),
                    (-7., 7.),
                    (-10., 7.),
                    (-11., 4.),
                    (-9., -4.),
                    (-6., -6.),
                ]);
                path(&[(-8., -1.), (-3., -1.)]);
                path(&[(-5.5, -3.5), (-5.5, 1.5)]);
                painter.circle_filled(point(4., -1.), 1.1 * scale, color);
                painter.circle_filled(point(7., -3.), 1.1 * scale, color);
            }
            Self::Note => {
                path(&[(-7., -10.), (2., -10.), (7., -5.), (7., 10.), (-7., 10.), (-7., -10.)]);
                path(&[(2., -10.), (2., -5.), (7., -5.)]);
                path(&[(-3., 0.), (3., 0.)]);
                path(&[(-3., 4.), (3., 4.)]);
            }
        }
    }
}

fn board_fullscreen_button(ui: &mut egui::Ui, fullscreen: bool) {
    let rect = egui::Rect::from_center_size(ui.max_rect().right_top(), Vec2::splat(28.0));
    let mut button_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("board-fullscreen")
            .max_rect(rect)
            .layout(egui::Layout::centered_and_justified(
                egui::Direction::TopDown,
            )),
    );
    let response = button_ui
        .add(egui::Button::new(""))
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let label = if fullscreen {
        "Exit fullscreen"
    } else {
        "Fullscreen board"
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));

    let center = response.rect.center();
    let stroke = egui::Stroke::new(1.5_f32, ui.style().interact(&response).fg_stroke.color);
    let (corner, end) = if fullscreen { (3.0, 7.0) } else { (7.0, 3.0) };
    for x in [-1.0, 1.0] {
        for y in [-1.0, 1.0] {
            ui.painter().add(egui::Shape::line(
                vec![
                    center + Vec2::new(end * x, corner * y),
                    center + Vec2::new(corner * x, corner * y),
                    center + Vec2::new(corner * x, end * y),
                ],
                stroke,
            ));
        }
    }

    let escape = fullscreen
        && shortcut_pressed(&response, &egui::KeyboardShortcut::new(egui::Modifiers::NONE, egui::Key::Escape));
    let hint = if fullscreen { "Exit fullscreen (Esc)" } else { label };
    if keyed(response, CMD, egui::Key::F, hint) || escape {
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
    }
}

fn top_shadow(painter: &egui::Painter, rect: egui::Rect, depth: u8) {
    for i in 0..depth {
        let y = rect.top() + i as f32 + 0.5;
        let alpha = (36.0 * (1.0 - i as f32 / depth as f32).powi(2)) as u8;
        painter.hline(rect.x_range(), y, egui::Stroke::new(1.0_f32, Color32::from_black_alpha(alpha)));
    }
}

/// Colour and badge symbol for a game-review verdict.
fn quality_style(quality: engine::Quality) -> (Color32, &'static str) {
    match quality {
        // Vivid sky blue and blood red for the extremes; bookcloth green, muted sage, ochre and ribbon orange after docs/design.md.
        engine::Quality::Brilliant => (BRILLIANT, "!!"),
        engine::Quality::Best => (CLOTH, "★"),
        engine::Quality::Good => (Color32::from_rgb(110, 122, 92), "✔"),
        engine::Quality::Inaccuracy => (Color32::from_rgb(184, 138, 40), "?!"),
        engine::Quality::Mistake => (RIBBON, "?"),
        engine::Quality::Blunder => (BLUNDER, "??"),
    }
}

/// A review verdict's round badge centred at `at`.
fn paint_badge(painter: &egui::Painter, at: egui::Pos2, radius: f32, quality: engine::Quality) {
    let (color, symbol) = quality_style(quality);
    painter.circle_filled(at + Vec2::new(0.0, 1.5), radius, Color32::from_black_alpha(50));
    painter.circle(at, radius, color, egui::Stroke::new(1.5_f32, IVORY));
    // Star and tick are drawn as shapes so they sit exactly in the centre.
    match quality {
        engine::Quality::Best => {
            let point = |i: usize, r: f32| {
                let angle = std::f32::consts::PI * (i as f32 / 5.0 - 0.5);
                at + Vec2::angled(angle) * r + Vec2::new(0.0, radius * 0.06)
            };
            let (outer, inner) = (radius * 0.62, radius * 0.25);
            // A concave star as a convex pentagon plus five point triangles.
            painter.add(egui::Shape::convex_polygon((0..5).map(|i| point(2 * i + 1, inner)).collect(), IVORY, egui::Stroke::NONE));
            for i in 0..5 {
                painter.add(egui::Shape::convex_polygon(vec![point((2 * i + 9) % 10, inner), point(2 * i, outer), point(2 * i + 1, inner)], IVORY, egui::Stroke::NONE));
            }
        }
        engine::Quality::Good => {
            let tick = [Vec2::new(-0.42, 0.02), Vec2::new(-0.12, 0.32), Vec2::new(0.42, -0.28)].map(|v| at + v * radius);
            painter.add(egui::Shape::line(tick.to_vec(), egui::Stroke::new(radius * 0.2, IVORY)));
        }
        _ => {
            painter.text(at, egui::Align2::CENTER_CENTER, symbol, egui::FontId::proportional(radius * 1.1), IVORY);
        }
    }
}

/// An arrow from `start` to `end`, its shaft beginning `inset` along; returns the tail and the base of its head.
fn paint_arrow(painter: &egui::Painter, start: egui::Pos2, end: egui::Pos2, color: Color32, head: f32, width: f32, inset: f32) -> (egui::Pos2, egui::Pos2) {
    let dir = (end - start).normalized();
    let normal = dir.rot90();
    let base = end - dir * head;
    painter.line_segment([start + dir * inset, base], egui::Stroke::new(width, color));
    painter.add(egui::Shape::convex_polygon(vec![end, base + normal * head * 0.6, base - normal * head * 0.6], color, egui::Stroke::NONE));
    (start, base)
}

/// One of your drawings in Lichess's brush colours: a circle when it starts and ends on one square, else an arrow.
fn paint_drawing(painter: &egui::Painter, from: egui::Pos2, to: egui::Pos2, brush: char, cell: f32) {
    let color = match brush {
        'R' => Color32::from_rgba_unmultiplied(136, 32, 32, 200),
        'B' => Color32::from_rgba_unmultiplied(0, 48, 136, 200),
        'Y' => Color32::from_rgba_unmultiplied(230, 143, 0, 200),
        _ => Color32::from_rgba_unmultiplied(21, 120, 27, 200),
    };
    if from == to {
        painter.circle_stroke(from, cell * 0.46, egui::Stroke::new(cell * 0.07, color));
    } else {
        paint_arrow(painter, from, to, color, cell * 0.36, cell * 0.14, cell * 0.2);
    }
}

/// The evaluation bar's inside: White's share `fill` in ivory from White's edge, labelled at the leading side's end.
fn paint_evaluation(painter: &egui::Painter, bar: egui::Rect, white_share: f32, fill: f32, label: String, flipped: bool) {
    painter.rect_filled(bar, 0.0, Color32::from_rgb(44, 44, 40));
    let white_height = bar.height() * fill;
    let white_top = if flipped { bar.top() } else { bar.bottom() - white_height };
    painter.rect_filled(egui::Rect::from_min_size(egui::pos2(bar.left(), white_top), Vec2::new(bar.width(), white_height)), 0.0, IVORY);
    let white_advantage = white_share >= 0.5;
    let at_top = white_advantage == flipped;
    let label_pos = egui::pos2(bar.center().x, if at_top { bar.top() + 12.0 } else { bar.bottom() - 12.0 });
    let font_size = if label.len() > 5 { 9.0 } else { 11.0 };
    painter.text(label_pos, egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(font_size), if white_advantage { INK } else { Color32::WHITE });
    painter.line_segment([egui::pos2(bar.left(), bar.center().y), egui::pos2(bar.right(), bar.center().y)], egui::Stroke::new(1.0_f32, Color32::from_rgb(150, 150, 145)));
}

fn parse_san(before: &shakmaty::Chess, san: &str) -> Option<Move> {
    san.parse::<shakmaty::san::SanPlus>().ok()?.san.to_move(before).ok()
}

/// What Copy Board Image can include, in the order of `App::image_parts`.
const IMAGE_PARTS: [&str; 6] = ["Coordinates", "Last move", "Arrows and circles", "Review mark", "Evaluation bar", "Players and move"];

/// A move mark's symbol, colour and name, for NAGs 1–6; the colours follow `quality_style`.
/// The move list: the game's moves as a two-column scoresheet, broken wherever side lines or comments branch off.
/// Side lines follow as indented blocks of clickable moves, nested lines indented again.
struct Sheet<'a> {
    replay: &'a Replay,
    /// For the board preview when hovering a move.
    board_art: &'a BoardArt,
    flipped: bool,
    loaded: &'a mut Loaded,
    /// Branch points whose side lines are folded into a one-line summary.
    folded: &'a mut HashSet<usize>,
    first_added: usize,
    current: usize,
    /// Scroll the current move into view; only once per move, so the list can still be scrolled by hand.
    scroll: bool,
    editable: bool,
    /// Move practice: the moves after the current one are the answers, so they are hidden.
    practising: bool,
    next: usize,
    rebuild: bool,
    edited: bool,
    /// "Delete from here" was chosen on this move; the app asks before deleting.
    delete_from: Option<usize>,
}

/// One piece of the scoresheet, in reading order.
#[derive(Debug, PartialEq)]
enum Entry {
    /// A move number with White's and Black's moves; a missing White move shows "…" after a break.
    Row(usize, Option<usize>, Option<usize>),
    Comment(usize),
    /// Side lines from a node: its children except the game's next move.
    Branches(usize, Option<usize>),
}

impl Sheet<'_> {
    fn show(&mut self, ui: &mut egui::Ui, full_tree: bool) {
        let replay = self.replay;
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
        ui.spacing_mut().button_padding = Vec2::new(8.0, 3.0);
        ui.horizontal(|ui| {
            let start = ui.selectable_label(self.current == 0, "Starting position");
            if start.clicked() {
                self.next = 0;
            }
            if self.current == 0 && self.scroll {
                start.scroll_to_me(Some(egui::Align::Center));
            }
            if full_tree {
                let main = replay.line(0);
                let last = *main.last().unwrap();
                let forks: Vec<usize> = (0..replay.nodes.len())
                    .filter(|&p| replay.nodes[p].children.len() > 1 || (p == last && !replay.nodes[p].children.is_empty()))
                    .collect();
                if !forks.is_empty() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let fold = self.folded.is_empty();
                        let label = RichText::new(if fold { "Fold side lines" } else { "Unfold side lines" }).size(12.0).color(MUTED);
                        if ui.add(egui::Button::new(label).frame(false)).clicked() {
                            if fold {
                                self.folded.extend(&forks);
                            } else {
                                self.folded.clear();
                            }
                        }
                    });
                }
            }
        });
        let entries = if full_tree { scoresheet(replay, &self.loaded.notes) } else { study_rows(replay, self.current) };
        let height = ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y;
        let cell = Vec2::new(((ui.available_width() - 36.0) / 2.0).floor(), height);
        let mut stripe = false;
        for entry in entries {
            match entry {
                Entry::Row(number, white, black) => {
                    let background = ui.painter().add(egui::Shape::Noop);
                    let rect = ui
                        .horizontal(|ui| {
                            ui.add_sized([24.0, height], egui::Label::new(RichText::new(format!("{number}.")).size(12.5).color(MUTED)));
                            match white {
                                Some(id) => {
                                    self.token(ui, id, false, Some(cell));
                                }
                                None => {
                                    ui.allocate_ui_with_layout(cell, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                        ui.set_min_size(cell);
                                        ui.add_space(ui.spacing().button_padding.x);
                                        ui.label(RichText::new("…").color(MUTED));
                                    });
                                }
                            }
                            if let Some(id) = black {
                                self.token(ui, id, false, Some(cell));
                            }
                        })
                        .response
                        .rect;
                    if stripe {
                        let rect = rect.with_max_x(ui.max_rect().right());
                        ui.painter().set(background, egui::Shape::rect_filled(rect, 4, STUDY_PAPER));
                    }
                    stripe = !stripe;
                }
                Entry::Comment(id) => {
                    egui::Frame::new().inner_margin(egui::Margin { left: 30, right: 4, top: 1, bottom: 3 }).show(ui, |ui| {
                        self.note(ui, id);
                    });
                }
                Entry::Branches(parent, skip) => self.branches(ui, parent, skip, 1),
            }
        }
    }

    /// The side lines from `parent` as one indented block, or as a one-line summary when folded.
    fn branches(&mut self, ui: &mut egui::Ui, parent: usize, skip: Option<usize>, depth: usize) {
        let replay = self.replay;
        let lines: Vec<usize> = replay.nodes[parent].children.iter().copied().filter(|&c| Some(c) != skip).collect();
        if lines.is_empty() {
            return;
        }
        let indent = if depth == 1 { 28.0 } else { 0.0 };
        // A folded block still opens while the current move is inside it.
        let mut node = self.current;
        let mut inside = false;
        while let Some(up) = replay.nodes[node].parent {
            if up == parent && lines.contains(&node) {
                inside = true;
                break;
            }
            node = up;
        }
        let tint = Color32::from_rgba_unmultiplied(203, 185, 155, 40);
        let color = if depth == 1 { RIBBON } else { BEVEL };
        if self.folded.contains(&parent) && !inside {
            let mut summary: Vec<String> = lines.iter().take(3).map(|&c| if self.hidden(c) { "…".into() } else { replay.label(c) }).collect();
            if lines.len() > 3 {
                summary.push(format!("+{} more", lines.len() - 3));
            }
            let pill = egui::Frame::new()
                .fill(tint)
                .corner_radius(4)
                .inner_margin(egui::Margin { left: 18, right: 8, top: 1, bottom: 1 })
                .outer_margin(egui::Margin { left: indent as i8, ..Default::default() })
                .show(ui, |ui| ui.label(RichText::new(summary.join("  ·  ")).size(12.0).italics().color(MUTED)))
                .response
                .rect;
            let pill = pill.with_min_x(pill.min.x + indent);
            let open = ui.interact(pill, ui.id().with(("unfold", parent)), egui::Sense::click()).on_hover_text("Show these side lines");
            triangle(ui.painter(), egui::pos2(pill.min.x + 9.0, pill.center().y), false, if open.hovered() { INK } else { color });
            if open.clicked() {
                self.folded.remove(&parent);
            }
            return;
        }
        let mut ticks = Vec::new();
        let block = egui::Frame::new()
            // Low alpha, so each nested block reads a shade darker than the one around it.
            .fill(tint)
            .corner_radius(4)
            .inner_margin(egui::Margin { left: 18, right: 4, top: 3, bottom: 3 })
            .outer_margin(egui::Margin { left: indent as i8, ..Default::default() })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                for &start in &lines {
                    ticks.push(self.line(ui, start, depth));
                }
            })
            .response
            .rect;
        let block = block.with_min_x(block.min.x + indent);
        // The guide strip on the left is a tree of the lines, and folds them when clicked.
        let gutter = ui
            .interact(egui::Rect::from_min_size(block.min, Vec2::new(16.0, block.height())), ui.id().with(("fold", parent)), egui::Sense::click())
            .on_hover_text("Fold these side lines");
        let stroke = egui::Stroke::new(1.5_f32, if gutter.hovered() { INK } else { color.gamma_multiply(0.55) });
        let x = block.min.x + 8.5;
        let last = ticks.last().copied().unwrap_or(block.top());
        ui.painter().vline(x, (block.top() + 4.0)..=last, stroke);
        for y in ticks {
            ui.painter().hline(x..=x + 6.0, y, stroke);
        }
        if gutter.hovered() {
            triangle(ui.painter(), egui::pos2(x, block.top() + 6.0), true, INK);
        }
        if gutter.clicked() {
            self.folded.insert(parent);
        }
    }

    /// One side line from `start` along its first moves; its own side lines break it into nested blocks.
    fn line(&mut self, ui: &mut egui::Ui, start: usize, depth: usize) -> f32 {
        let replay = self.replay;
        let mut tick = None;
        let mut from = Some(start);
        while let Some(first) = from {
            let fork = ui
                .horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(1.0, 2.0);
                    ui.spacing_mut().button_padding = Vec2::new(3.0, 2.0);
                    let (mut id, mut numbered) = (first, true);
                    loop {
                        let rect = self.token(ui, id, numbered, None);
                        tick.get_or_insert(rect.center().y);
                        numbered = self.note(ui, id);
                        // Moves branching off here are shown right after this one, before the line goes on.
                        if id != start && replay.nodes[replay.nodes[id].parent.unwrap()].children.len() > 1 {
                            return Some(id);
                        }
                        match replay.nodes[id].children.first() {
                            Some(&child) => id = child,
                            None => return None,
                        }
                    }
                })
                .inner;
            from = fork.and_then(|id| {
                self.branches(ui, replay.nodes[id].parent.unwrap(), Some(id), depth + 1);
                replay.nodes[id].children.first().copied()
            });
        }
        tick.unwrap_or_default()
    }

    /// In Move practice, a move after the current one: an answer still to find.
    fn hidden(&self, id: usize) -> bool {
        self.practising && std::iter::successors(self.replay.nodes[id].parent, |&n| self.replay.nodes[n].parent).any(|n| n == self.current)
    }

    /// The note after a move, the PGN's comments among it, in the reader's grey; returns whether there was one.
    fn note(&self, ui: &mut egui::Ui, id: usize) -> bool {
        let Some(text) = self.loaded.notes.get(&id).map(|n| n.trim()).filter(|n| !n.is_empty()) else { return false };
        ui.label(RichText::new(text).size(12.5).italics().color(MUTED));
        true
    }

    /// A clickable move with its mark, tag and note signs: in a scoresheet `cell`, or inline in a side line with its
    /// number (`numbered` also numbers a Black move). Right-click marks it, double-click bookmarks it.
    fn token(&mut self, ui: &mut egui::Ui, id: usize, numbered: bool, cell: Option<Vec2>) -> egui::Rect {
        let replay = self.replay;
        let node = &replay.nodes[id];
        let tag = self.loaded.game.position_labels.get(&id).and_then(|t| t.first()).cloned();
        // Your mark, else the PGN's, else the game review's verdict, as on Lichess; a removed mark hides all.
        let game = &self.loaded.game;
        let glyph = replay
            .glyph(&game.glyphs, id)
            .or_else(|| {
                let review = game.review.as_ref().filter(|_| !game.glyphs.contains_key(&id))?;
                match review.moves.iter().find(|m| m.node == id)?.quality {
                    engine::Quality::Brilliant => Some(3),
                    engine::Quality::Inaccuracy => Some(6),
                    engine::Quality::Mistake => Some(2),
                    engine::Quality::Blunder => Some(4),
                    _ => None,
                }
            })
            .and_then(glyph_style);
        let side = cell.is_none();
        let size = 13.0;
        // Game moves in ink, the PGN's side lines a shade lighter, your own analysis in green.
        let ink = if replay.in_game(id) {
            INK
        } else if id >= self.first_added {
            GREEN
        } else {
            Color32::from_rgb(84, 78, 62)
        };
        let mut job = egui::text::LayoutJob::default();
        let add = |job: &mut egui::text::LayoutJob, text: RichText| {
            text.append_to(job, ui.style(), egui::FontSelection::Default, egui::Align::Center);
        };
        let half = replay.half_move(id);
        if side && (half.is_multiple_of(2) || numbered) {
            let dots = if half.is_multiple_of(2) { "." } else { "..." };
            add(&mut job, RichText::new(format!("{}{dots} ", half / 2 + 1)).size(size).color(MUTED));
        }
        let mut san = RichText::new(&node.san).size(size).color(ink);
        if self.current == id { san = san.font(desk_bold(size)); }
        add(&mut job, san);
        if let Some((symbol, color, _)) = glyph {
            add(&mut job, RichText::new(format!(" {symbol}")).font(desk_bold(11.5)).color(color));
        }
        if self.hidden(id) {
            // A blank bar the size of the move, with no preview.
            let galley = ui.painter().layout_job(job);
            let pad = ui.spacing().button_padding;
            let (rect, _) = ui.allocate_exact_size(cell.unwrap_or(galley.size() + 2.0 * pad), egui::Sense::hover());
            let bar = egui::Rect::from_center_size(egui::pos2(rect.left() + pad.x + galley.size().x / 2.0, rect.center().y), galley.size() * Vec2::new(1.0, 0.7));
            ui.painter().rect_filled(bar, 3, MUTED.gamma_multiply(0.3));
            return rect;
        }
        if !side {
            let siblings = replay.nodes[node.parent.unwrap()].children.len();
            if siblings > 1 {
                add(&mut job, RichText::new(format!(" +{}", siblings - 1)).font(desk_bold(11.0)).color(RIBBON));
            }
            if self.loaded.notes.get(&id).is_some_and(|n| !n.trim().is_empty()) {
                add(&mut job, RichText::new(" ●").size(8.0).color(RIBBON));
            }
        }
        if let Some(tag) = &tag {
            add(&mut job, RichText::new(" ◆").size(9.0).color(tag_color(tag)));
        }
        if let Some(clock) = replay.command(id, "clk").filter(|_| !side) {
            add(&mut job, RichText::new(format!("  {}", clock.strip_prefix("0:").unwrap_or(clock))).size(11.0).color(MUTED));
        }
        let mut button = egui::Button::selectable(self.current == id, job).truncate();
        if self.current == id {
            button = button.fill(STUDY_ACTIVE).stroke(egui::Stroke::NONE);
        }
        let enabled = node.position.is_some();
        let response = if let Some(cell) = cell {
            ui.allocate_ui_with_layout(cell, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_min_size(cell);
                ui.add_enabled(enabled, button)
            }).inner
        } else {
            ui.add_enabled(enabled, button)
        }.on_disabled_hover_text("This move from the PGN is illegal here");
        let response = match &node.position {
            Some(position) => response.on_hover_ui(|ui| {
                ui.set_max_width(184.0);
                ui.label(RichText::new(replay.label(id)).strong());
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(184.0), egui::Sense::hover());
                mini_board(ui.painter(), self.board_art, rect, position.board(), self.flipped, None);
            }),
            None => response,
        };
        if self.current == id && self.scroll {
            response.scroll_to_me(Some(egui::Align::Center));
        }
        if response.clicked() {
            self.next = id;
        }
        let loaded = &mut *self.loaded;
        // Right-click a move to mark it, as Lichess's ! ? buttons.
        response.context_menu(|ui| {
            let mut chosen = None;
            for nag in [3, 1, 5, 6, 2, 4] {
                let (symbol, color, name) = glyph_style(nag).unwrap();
                let text = RichText::new(format!("{symbol}  {name}")).color(color);
                if ui.add(egui::Button::selectable(glyph.is_some_and(|g| g.0 == symbol), text)).clicked() {
                    chosen = Some(nag);
                }
            }
            if glyph.is_some() && ui.button("Remove mark").clicked() {
                chosen = Some(0);
            }
            if let Some(nag) = chosen {
                loaded.game.glyphs.insert(id, nag);
                self.edited = true;
                ui.close();
            }
            if !self.editable {
                return;
            }
            let parent = node.parent.unwrap();
            let first = replay.nodes[parent].children[0];
            let promotable = first != id && !replay.in_game(first) && node.position.is_some();
            let branches = replay.branches_to(id);
            let to_main = node.position.is_some() && !branches.is_empty();
            ui.separator();
            // When this branch is the only one in the way, promoting it already makes the main line.
            if promotable && branches != [id] && ui.button("Promote variation").on_hover_text("Make this move the continuation of its line").clicked() {
                loaded.game.promote(replay, id);
                self.rebuild = true;
            }
            if to_main
                && ui.button("Set as main line").on_hover_text("Make this whole line the main line. If it replaces the game's own moves, those become a side line.").clicked()
            {
                self.next = loaded.game.set_main_line(replay, &mut loaded.notes, id).unwrap_or(id);
                self.rebuild = true;
            }
            if ui.button("Delete from here").on_hover_text("Remove this move and everything after it, with their notes").clicked() {
                self.delete_from = Some(id);
                ui.close();
            }
            if self.rebuild {
                self.edited = true;
                ui.close();
            }
        });
        if response.double_clicked() {
            let marks = &mut loaded.game.bookmarks;
            if !marks.remove(&id) {
                marks.insert(id);
            }
            self.edited = true;
        }
        // A ribbon strip inside the move's left padding marks a bookmark.
        if loaded.game.bookmarks.contains(&id) {
            let strip = egui::Rect::from_min_size(response.rect.left_top(), Vec2::new(if side { 2.0 } else { 3.0 }, response.rect.height()));
            ui.painter().rect_filled(strip, 1, RIBBON);
        }
        response.rect
    }
}

/// The line through the board position, paired by full move even when a FEN starts with Black.
fn study_rows(replay: &Replay, current: usize) -> Vec<Entry> {
    let mut line = replay.line(current);
    while let Some(next) = replay.next(*line.last().unwrap()) { line.push(next); }
    line[1..].chunk_by(|a, b| replay.half_move(*a) / 2 == replay.half_move(*b) / 2)
        .map(|pair| {
            let half = replay.half_move(pair[0]);
            let (white, black) = if half.is_multiple_of(2) {
                (Some(pair[0]), pair.get(1).copied())
            } else {
                (None, Some(pair[0]))
            };
            Entry::Row(half / 2 + 1, white, black)
        }).collect()
}

/// The scoresheet's rows, with the notes and side lines that break them, for the game's main line.
fn scoresheet(replay: &Replay, notes: &crate::pgn::Notes) -> Vec<Entry> {
    let mut main = replay.line(0);
    // Analysis played on from the game's last move continues the columns, so a fresh board's moves are not a side line.
    while let Some(next) = replay.next(*main.last().unwrap()) {
        main.push(next);
    }
    let last = *main.last().unwrap();
    let commented = |id: usize| notes.get(&id).is_some_and(|n| !n.trim().is_empty());
    let mut entries = Vec::new();
    if commented(0) {
        entries.push(Entry::Comment(0));
    }
    let mut row: Option<(usize, Option<usize>, Option<usize>)> = None;
    for &id in &main[1..] {
        let half = replay.half_move(id);
        let number = half / 2 + 1;
        if half.is_multiple_of(2) {
            entries.extend(row.take().map(|(n, w, b)| Entry::Row(n, w, b)));
            row = Some((number, Some(id), None));
        } else if let Some((n, _, black)) = &mut row
            && *n == number
        {
            *black = Some(id);
        } else {
            entries.extend(row.take().map(|(n, w, b)| Entry::Row(n, w, b)));
            row = Some((number, None, Some(id)));
        }
        let parent = replay.nodes[id].parent.unwrap();
        let forks = replay.nodes[parent].children.len() > 1;
        if half % 2 == 1 || forks || commented(id) {
            entries.extend(row.take().map(|(n, w, b)| Entry::Row(n, w, b)));
        }
        if commented(id) {
            entries.push(Entry::Comment(id));
        }
        if forks {
            entries.push(Entry::Branches(parent, Some(id)));
        }
    }
    entries.extend(row.take().map(|(n, w, b)| Entry::Row(n, w, b)));
    // A first move after the end that the board cannot play.
    if !replay.nodes[last].children.is_empty() {
        entries.push(Entry::Branches(last, None));
    }
    entries
}

/// Each node's column in the line tree under `root`, None outside it: a move continues its parent's
/// column when it is the first continuation, else it opens a new column right of all the columns before it.
fn tree_columns(replay: &Replay, root: usize) -> Vec<Option<usize>> {
    let (mut columns, mut last) = (vec![None; replay.nodes.len()], 0);
    // Columns are taken in depth-first order, so a first continuation's whole subtree comes before its siblings.
    let mut stack = vec![(root, Some(0))];
    while let Some((node, column)) = stack.pop() {
        let column = column.unwrap_or_else(|| {
            last += 1;
            last
        });
        columns[node] = Some(column);
        let children = &replay.nodes[node].children;
        stack.extend(children.iter().enumerate().rev().map(|(i, &child)| (child, (i == 0).then_some(column))));
    }
    columns
}

/// The moves from the start up to and including `node`.
fn moves_to(replay: &Replay, node: usize) -> Vec<usize> {
    let mut moves: Vec<usize> = std::iter::successors(Some(node), |&n| replay.nodes[n].parent).filter(|&n| n > 0).collect();
    moves.reverse();
    moves
}

/// A move as PGN writes it: "3.Nf3" for White, "3…Nf6" for Black when `number` asks for it, else "Nf6".
fn move_label(replay: &Replay, node: usize, number: bool) -> String {
    let half = replay.half_move(node);
    let san = &replay.nodes[node].san;
    match (half.is_multiple_of(2), number) {
        (true, _) => format!("{}.{san}", half / 2 + 1),
        (false, true) => format!("{}…{san}", half / 2 + 1),
        (false, false) => san.clone(),
    }
}

/// The board editor and move previews share the main board's square and piece art.
/// With `glide`, the pieces that moved since that board are `t` (0 to 1) of the way along their slide.
fn mini_board(painter: &egui::Painter, board_art: &BoardArt, rect: egui::Rect, board: &shakmaty::Board, flipped: bool, glide: Option<(&shakmaty::Board, f32)>) {
    let cell = rect.width() / 8.0;
    let sliding = glide.map(|(before, _)| slides(before, board)).unwrap_or_default();
    let corner = |square: Square| {
        let (file, rank) = (square.file() as usize, square.rank() as usize);
        let (col, row) = if flipped { (7 - file, rank) } else { (file, 7 - rank) };
        rect.min + Vec2::new(col as f32 * cell, row as f32 * cell)
    };
    for row in 0..8 {
        for col in 0..8 {
            let (file, rank) = if flipped { (7 - col, row) } else { (col, 7 - row) };
            let at = Square::new((rank * 8 + file) as u32);
            let square = egui::Rect::from_min_size(rect.min + Vec2::new(col as f32 * cell, row as f32 * cell), Vec2::splat(cell));
            board_art.paint_square(painter, square, [col, row], false, false);
            // A captured piece stays put until the capturer lands on it.
            let shown = sliding.iter().find(|s| s.2 == at).map_or(board.piece_at(at), |s| s.3);
            if let Some(piece) = shown {
                painter.image(board_art.pieces.id(), square, piece_uv(piece), Color32::WHITE);
            }
        }
    }
    let progress = glide.map_or(1.0, |(_, t)| 1.0 - (1.0 - t).powi(3));
    for &(piece, from, to, _) in &sliding {
        let at = corner(from) + (corner(to) - corner(from)) * progress;
        painter.image(board_art.pieces.id(), egui::Rect::from_min_size(at, Vec2::splat(cell)), piece_uv(piece), Color32::WHITE);
    }
}

/// How long a move takes to glide on a board, in seconds.
const SLIDE: f32 = 0.2;

/// Each piece that arrived on a square, with the nearest square it left and the piece it lands on.
fn slides(old: &shakmaty::Board, new: &shakmaty::Board) -> Vec<(shakmaty::Piece, Square, Square, Option<shakmaty::Piece>)> {
    new.clone().into_iter().filter(|&(to, piece)| old.piece_at(to) != Some(piece)).filter_map(|(to, piece)| {
        let from = old.clone().into_iter().filter(|&(s, p)| p == piece && new.piece_at(s) != Some(piece)).map(|(s, _)| s).min_by_key(|s| s.distance(to))?;
        Some((piece, from, to, old.piece_at(to)))
    }).collect()
}

/// A small filled triangle pointing down (open) or right (folded); the fonts lack ▾ and ▸.
const CMD: egui::Modifiers = egui::Modifiers::COMMAND;
const CMD_SHIFT: egui::Modifiers = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);

/// A button's click or its keyboard shortcut, which the hover hint shows after `hint`. The shortcut works
/// while the button is shown, enabled and not behind a dialog.
fn keyed(response: egui::Response, modifiers: egui::Modifiers, key: egui::Key, hint: &str) -> bool {
    let shortcut = egui::KeyboardShortcut::new(modifiers, key);
    let keys = response.ctx.format_shortcut(&shortcut);
    let pressed = shortcut_pressed(&response, &shortcut);
    let hint = if hint.is_empty() { keys } else { format!("{hint} · {keys}") };
    response.on_hover_text(hint).clicked() || pressed
}

fn shortcut_pressed(response: &egui::Response, shortcut: &egui::KeyboardShortcut) -> bool {
    response.enabled()
        && response.ctx.memory(|m| m.allows_interaction(response.layer_id))
        // Plain-key shortcuts must not fire while typing in a text field.
        && (!shortcut.modifiers.is_none() || !response.ctx.wants_keyboard_input())
        && response.ctx.input_mut(|i| i.modifiers.matches_exact(shortcut.modifiers) && i.consume_shortcut(shortcut))
}

fn triangle(painter: &egui::Painter, center: egui::Pos2, down: bool, color: Color32) {
    let (a, b) = (3.5, 2.2);
    let points = if down {
        vec![center + Vec2::new(-a, -b), center + Vec2::new(a, -b), center + Vec2::new(0.0, b + 1.0)]
    } else {
        vec![center + Vec2::new(-b, -a), center + Vec2::new(b + 1.0, 0.0), center + Vec2::new(-b, a)]
    };
    painter.add(egui::Shape::convex_polygon(points, color, egui::Stroke::NONE));
}

fn glyph_style(nag: u8) -> Option<(&'static str, Color32, &'static str)> {
    Some(match nag {
        1 => ("!", Color32::from_rgb(110, 122, 92), "Good move"),
        2 => ("?", RIBBON, "Mistake"),
        3 => ("!!", BRILLIANT, "Brilliant move"),
        4 => ("??", BLUNDER, "Blunder"),
        5 => ("!?", Color32::from_rgb(70, 110, 150), "Interesting move"),
        6 => ("?!", Color32::from_rgb(184, 138, 40), "Dubious move"),
        _ => return None,
    })
}

const MATERIAL_PANEL_WIDTH: f32 = 310.0;

fn material_panel(ui: &egui::Ui, rect: egui::Rect, art: egui::TextureId, captures: ByColor<ByRole<u8>>, first: Color, balance: i32) {
    let painter = ui.painter_at(rect);
    painter.rect(rect, 8, LIBRARY_PAPER.gamma_multiply(0.55), egui::Stroke::new(1.0_f32, BEVEL), egui::StrokeKind::Inside);
    let y = rect.center().y;
    let title = painter.text(
        rect.left_center() + Vec2::new(13.0, 0.0),
        egui::Align2::LEFT_CENTER,
        "Material",
        desk_bold(13.0),
        INK,
    );
    let info = rect.right_center() - Vec2::new(20.0, 0.0);
    painter.circle_stroke(info, 9.0, egui::Stroke::new(1.0_f32, MUTED));
    painter.text(info, egui::Align2::CENTER_CENTER, "i", egui::FontId::proportional(12.0), MUTED);
    let help = "Each side shows the pieces it has lost. The signed score is its material difference on the board, in pawns. A blank score means the material is equal.";
    let response = ui.interact(egui::Rect::from_center_size(info, Vec2::splat(22.0)), ui.id().with("material-info"), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, help));
    response.on_hover_cursor(egui::CursorIcon::Help).on_hover_text(help);

    let left = title.right() + 14.0;
    let right = info.x - 19.0;
    let middle = (left + right) / 2.0;
    painter.vline(middle, egui::Rangef::new(y - 10.0, y + 10.0), egui::Stroke::new(1.0_f32, BEVEL));
    for (side, advantage, start, end) in [
        (first, balance, left, middle - 8.0),
        (!first, -balance, middle + 8.0, right),
    ] {
        let pill = egui::Rect::from_min_max(egui::pos2(start, y - 11.0), egui::pos2(end, y + 11.0));
        material_pill(ui, pill, art, side, captures[!side], advantage);
    }
}

fn material_pill(ui: &egui::Ui, rect: egui::Rect, art: egui::TextureId, side: Color, losses: ByRole<u8>, advantage: i32) {
    const ICON: f32 = 22.0;
    const STEP: f32 = 8.0;
    let roles = [
        (Role::Pawn, "pawn"),
        (Role::Knight, "knight"),
        (Role::Bishop, "bishop"),
        (Role::Rook, "rook"),
        (Role::Queen, "queen"),
    ];
    let lost = roles.iter().map(|(role, _)| losses[*role]).sum::<u8>();
    let painter = ui.painter();
    let (fill, ink) = if advantage < 0 {
        (Color32::from_rgb(240, 207, 195), Color32::from_rgb(153, 44, 35))
    } else {
        (FOLD.gamma_multiply(0.34), INK)
    };
    painter.rect_filled(rect, 11, fill);
    let score = (advantage != 0).then(|| {
        let sign = if advantage > 0 { '+' } else { '−' };
        let color = if advantage > 0 { GREEN } else { ink };
        painter.layout_no_wrap(
            format!("{sign}{}", advantage.abs()),
            egui::FontId::proportional(12.0),
            color,
        )
    });
    let score_width = score.as_ref().map_or(0.0, |text| text.size().x);
    let art_width = |count| ICON + STEP * f32::from(count - 1);
    let icons: f32 = roles.iter().map(|(role, _)| losses[*role]).filter(|count| *count > 0).map(art_width).sum();
    let gap = if lost > 0 && score.is_some() { 4.0 } else { 0.0 };
    let scale = if lost == 0 { 1.0 } else { ((rect.width() - score_width - gap - 10.0) / icons).clamp(0.0, 1.0) };
    let mut x = rect.center().x - (icons * scale + gap + score_width) / 2.0;
    let y = rect.center().y;
    let mut groups = Vec::new();
    for (role, name) in roles {
        let count = losses[role];
        if count == 0 { continue; }
        let uv = piece_uv(Piece { color: side, role });
        for i in 0..count {
            let center = egui::pos2(x + (ICON / 2.0 + STEP * f32::from(i)) * scale, y);
            painter.image(art, egui::Rect::from_center_size(center, Vec2::splat(ICON * scale)), uv, Color32::WHITE);
        }
        x += art_width(count) * scale;
        let plural = if count == 1 { "" } else { "s" };
        groups.push(format!("{count} {name}{plural}"));
    }
    if let Some(score) = score {
        painter.galley(egui::pos2(x + gap, y - score.size().y / 2.0), score, ink);
    }

    let name = if side.is_white() { "White" } else { "Black" };
    let mut label = if lost == 0 {
        format!("{name} has lost no pieces")
    } else {
        format!("{name} lost {}", groups.join(", "))
    };
    label.push_str(&if advantage == 0 {
        " · Material equal".into()
    } else {
        format!(" · Material {advantage:+}")
    });
    let response = ui.interact(rect, ui.id().with(("material", side)), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &label));
    response.on_hover_text(label);
}

fn piece_uv(piece: Piece) -> egui::Rect {
    let column = match piece.role {
        Role::King => 0,
        Role::Queen => 1,
        Role::Bishop => 2,
        Role::Knight => 3,
        Role::Rook => 4,
        Role::Pawn => 5,
    };
    let top = if piece.color == Color::White { 0.0 } else { 0.5 };
    egui::Rect::from_min_max(egui::pos2(column as f32 / 6.0, top), egui::pos2((column + 1) as f32 / 6.0, top + 0.5))
}

const GLIDE_STEPS: u16 = 6;
const GLIDE_DELAY: u16 = 4; // hundredths of a second

#[derive(Clone, Copy)]
struct GifMotion {
    movement: Move,
    child: usize,
    progress: f32,
}

// Animate the fill, keeping real score labels on their own side of the bar.
// An unscored endpoint uses an unlabelled midpoint, never a fabricated score.
fn glide_evaluation(from: Option<(f32, String)>, to: Option<(f32, String)>, progress: f32) -> Option<(f32, String)> {
    if from.is_none() && to.is_none() {
        return None;
    }
    let (start, old_label) = from.unwrap_or((0.5, String::new()));
    let (end, new_label) = to.unwrap_or((0.5, String::new()));
    let fill = egui::lerp(start..=end, progress);
    let crossed = (start >= 0.5) != (fill >= 0.5);
    let label = if crossed || progress >= 1.0 { new_label } else { old_label };
    Some((fill, label))
}

fn moving_pieces(m: Move) -> [Option<(Square, Square)>; 2] {
    let rook = match m {
        Move::Castle { king, rook } => {
            let file = if rook.file() > king.file() { shakmaty::File::F } else { shakmaty::File::D };
            Some((rook, Square::from_coords(file, king.rank())))
        }
        _ => None,
    };
    [rook, m.from().map(|from| (from, move_destination(m)))]
}

fn move_destination(movement: Move) -> Square {
    match movement {
        Move::Castle { king, rook } => Square::from_coords(
            if rook.file() > king.file() {
                shakmaty::File::G
            } else {
                shakmaty::File::C
            },
            king.rank(),
        ),
        _ => movement.to(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pgn::Token;

    #[test]
    fn engine_lines_much_worse_than_the_best_are_weak() {
        // +1.5, +1.2, -2 and -4 as White's winning chances, the top line first.
        let lines: Vec<_> = [63.5, 60.9, 32.4, 18.7].into_iter().enumerate().map(|(i, white_chance)| engine::Evaluation {
            score: String::new(), depth: 20, line: String::new(), best: None, white_chance, multipv: i + 1,
        }).collect();
        assert_eq!(lines.iter().map(|l| weak_line(&lines, l)).collect::<Vec<_>>(), [false, false, true, true]);
        // Black to move: the same gaps from Black's side.
        let black: Vec<_> = lines.iter().cloned().map(|l| engine::Evaluation { white_chance: 100.0 - l.white_chance, ..l }).collect();
        assert_eq!(black.iter().map(|l| weak_line(&black, l)).collect::<Vec<_>>(), [false, false, true, true]);
    }

    #[test]
    fn every_font_loads_and_covers_game_text() {
        for font in Font::ALL {
            let ctx = egui::Context::default();
            font.apply(&ctx);
            let _ = ctx.run(Default::default(), |_| {});
            for id in [egui::FontId::proportional(14.0), desk_bold(14.0)] {
                assert!(ctx.fonts_mut(|f| f.has_glyphs(&id, "Nxd4 ½–½ — Đukić Каспаров")), "{font:?}");
            }
        }
    }

    #[test]
    fn button_shortcuts_need_their_exact_modifiers() {
        let press = |modifiers: egui::Modifiers| {
            let mut hits = (false, false);
            let events = vec![egui::Event::Key { key: egui::Key::E, physical_key: None, pressed: true, repeat: false, modifiers }];
            let _ = egui::Context::default().run(egui::RawInput { modifiers, events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    hits.0 = keyed(ui.button("Export results"), CMD_SHIFT, egui::Key::E, "");
                    hits.1 = keyed(ui.button("Export game"), CMD, egui::Key::E, "");
                });
            });
            hits
        };
        let cmd = egui::Modifiers { command: true, mac_cmd: true, ..Default::default() };
        assert_eq!(press(cmd), (false, true));
        assert_eq!(press(cmd.plus(egui::Modifiers::SHIFT)), (true, false));
        assert_eq!(press(egui::Modifiers::NONE), (false, false));
    }

    #[test]
    fn fullscreen_button_toggles_the_viewport_and_the_larger_board_accepts_moves() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            path,
            db,
        );
        app.show_analysis_board(None);
        let frame = |app: &mut App, fullscreen, events: Vec<egui::Event>| {
            let modifiers = events.iter().find_map(|event| match event {
                egui::Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            }).unwrap_or_default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1080.0, 720.0),
                )),
                modifiers,
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| app.board(ctx, fullscreen))
        };
        let cover = |output: &egui::FullOutput| {
            output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(rect)
                        if rect.stroke.color == CLOTH_SHADOW && rect.rect.width() > 200.0 =>
                    {
                        Some(rect.rect)
                    }
                    _ => None,
                })
                .unwrap()
        };
        let click = |pos| {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            vec![egui::Event::PointerMoved(pos), button(true), button(false)]
        };
        let sent_fullscreen = |output: egui::FullOutput, target| {
            output.viewport_output[&egui::ViewportId::ROOT].commands.iter()
                .any(|cmd| matches!(cmd, egui::ViewportCommand::Fullscreen(state) if *state == target))
        };

        let normal = cover(&frame(&mut app, false, vec![]));
        let workspace_corner = egui::pos2(1080.0 - 24.0, 24.0);
        assert!(sent_fullscreen(
            frame(&mut app, false, click(workspace_corner)),
            true
        ));

        let expanded = cover(&frame(&mut app, true, vec![]));
        assert!(expanded.width() > normal.width());
        let squares = expanded.shrink(22.0);
        let cell = squares.width() / 8.0;
        let square = |row: f32| squares.left_top() + Vec2::new(4.5, row + 0.5) * cell;
        frame(&mut app, true, click(square(6.0)));
        assert_eq!(app.selected_square, Some(Square::E2));
        frame(&mut app, true, click(square(4.0)));
        assert_eq!(app.replay.as_ref().unwrap().nodes[app.current].san, "e4");

        assert!(sent_fullscreen(
            frame(&mut app, true, click(workspace_corner)),
            false
        ));
        let cmd = egui::Modifiers { mac_cmd: true, ..CMD };
        let press_f = |modifiers| egui::Event::Key {
            key: egui::Key::F, physical_key: None, pressed: true, repeat: false, modifiers,
        };
        assert!(sent_fullscreen(frame(&mut app, false, vec![press_f(cmd)]), true));
        assert!(sent_fullscreen(frame(&mut app, true, vec![press_f(cmd)]), false));
        assert!(!sent_fullscreen(frame(&mut app, false, vec![press_f(cmd.plus(egui::Modifiers::SHIFT))]), true));

        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(sent_fullscreen(frame(&mut app, true, vec![escape]), false));
    }

    #[test]
    fn board_shows_captures_and_material_at_the_current_ply_and_orientation() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), path, db);
        let game = pgn_reader::Reader::new("1. e4 d5 2. exd5 Qxd5 3. c4 Qxc4 *".as_bytes())
            .read_game(&mut crate::pgn::Parser)
            .unwrap()
            .unwrap()
            .unwrap();
        app.show_scratch(game, None);
        let frame = |app: &mut App, current, width| {
            app.current = current;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, 720.0))),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| app.board(ctx, false));
            let cover = output.shapes.iter().find_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) if rect.stroke.color == CLOTH_SHADOW && rect.rect.width() > 200.0 => Some(rect.rect),
                _ => None,
            }).unwrap();
            let panel = output.shapes.iter().find_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) if rect.stroke.color == BEVEL && rect.rect.width() == MATERIAL_PANEL_WIDTH => Some(rect.rect),
                _ => None,
            }).unwrap();
            assert!(panel.right() <= width - 24.0 && panel.bottom() < cover.top());
            let icons: Vec<_> = output.shapes.iter().filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id == app.board_art.pieces.id() && panel.contains_rect(mesh.calc_bounds()) => {
                    Some((mesh.calc_bounds(), mesh.vertices[0].uv))
                }
                _ => None,
            }).collect();
            let scores: Vec<_> = output.shapes.iter().filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text)
                    if panel.contains(text.pos) && text.galley.text().starts_with(['+', '−']) =>
                {
                    Some((text.galley.text().to_owned(), text.pos))
                }
                _ => None,
            }).collect();
            (cover, icons, scores)
        };

        let (cover, icons, scores) = frame(&mut app, 6, 1080.0);
        assert_eq!(scores.len(), 2);
        let [(first, white), (second, _), (third, black)] = icons.as_slice() else { panic!("Expected three captured pieces") };
        assert_eq!(first.center().y, third.center().y);
        assert!(first.left() < second.left() && second.left() < first.right());
        assert_eq!((scores[0].0.as_str(), scores[1].0.as_str()), ("−1", "+1"));
        assert!(second.right() < scores[0].1.x && scores[0].1.x < third.left());
        assert!(third.right() < scores[1].1.x);
        assert_eq!(*white, piece_uv(Color::White.pawn()).min);
        assert_eq!(*black, piece_uv(Color::Black.pawn()).min);

        app.flip();
        app.board_art = BoardArt::load(&ctx, Theme::Cameo, &app.bookcloth);
        let (flipped_cover, icons, scores) = frame(&mut app, 6, 1080.0);
        assert_eq!(flipped_cover, cover);
        assert_eq!(icons.len(), 3);
        assert_eq!(icons[0].1, piece_uv(Color::Black.pawn()).min);
        assert_eq!(scores.len(), 2);
        assert_eq!((scores[0].0.as_str(), scores[1].0.as_str()), ("+1", "−1"));
        assert!(icons[0].0.right() < scores[0].1.x && scores[0].1.x < icons[1].0.left());

        let (earlier_cover, icons, scores) = frame(&mut app, 4, 1080.0);
        assert_eq!(earlier_cover, cover);
        assert_eq!(icons.len(), 2);
        assert!(scores.is_empty());
        let (_, icons, scores) = frame(&mut app, 0, 1080.0);
        assert!(icons.is_empty() && scores.is_empty());
        let (_, icons, scores) = frame(&mut app, 6, 400.0);
        assert_eq!(icons.len(), 3);
        assert_eq!(scores.len(), 2);
    }

    #[test]
    fn game_review_summary_fits_the_narrow_notebook() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            path,
            db,
        );
        app.show_analysis_board(None);
        app.loaded.as_mut().unwrap().game.review = Some(engine::Report {
            moves: [true, false]
                .into_iter()
                .map(|white| engine::ReviewedMove {
                    node: 1,
                    white,
                    quality: engine::Quality::Best,
                    accuracy: if white { 100.0 } else { 84.5 },
                    loss: 0.0,
                    score: String::new(),
                    best: String::new(),
                    depth: 12,
                })
                .collect(),
            milliseconds_per_position: 500,
        });

        let bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(212.0, 600.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(bounds),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.review_panel(ui, ctx))
                    .inner
            },
        );
        let text: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text),
                _ => None,
            })
            .collect();
        for shape in &text {
            assert!(
                bounds.contains_rect(shape.visual_bounding_rect()),
                "{} overflows the panel",
                shape.galley.text()
            );
        }
        let position = |label| {
            text.iter()
                .find(|text| text.galley.text() == label)
                .unwrap()
                .pos
        };
        let (white, black) = (position("100.0%"), position("84.5%"));
        assert_eq!(white.y, black.y);
        assert!(white.x < black.x && white.y < position("Move quality").y);
    }

    #[test]
    fn combined_theme_prefers_the_saved_theme_then_legacy_pieces() {
        assert_eq!(Theme::from_preferences(Some("Playroom"), Some("Stone"), Some("Walnut")), Theme::Playroom);
        assert_eq!(Theme::from_preferences(None, Some("Yuletide"), Some("Slate")), Theme::Yuletide);
        assert_eq!(Theme::from_preferences(None, None, Some("Walnut")), Theme::Folio);
        assert_eq!(Theme::from_preferences(None, None, Some("Slate")), Theme::Marble);
        assert_eq!(Theme::from_preferences(None, None, Some("Plum")), Theme::Cameo);
        assert_eq!(Theme::from_preferences(Some("Unknown"), None, None), Theme::Stone);
    }

    #[test]
    fn gif_bar_tracks_piece_progress_and_switches_sides() {
        let start = || Some((0.75, "+3".to_owned()));
        let end = || Some((0.25, "-3".to_owned()));
        assert_eq!(glide_evaluation(start(), end(), 0.25), Some((0.625, "+3".into())));
        assert_eq!(glide_evaluation(start(), end(), 0.75), Some((0.375, "-3".into())));
        assert_eq!(glide_evaluation(end(), start(), 0.5), Some((0.5, "+3".into())));
        assert_eq!(glide_evaluation(None, Some((1.0, "1-0".into())), 0.5), Some((0.75, String::new())));
        assert_eq!(glide_evaluation(None, None, 0.5), None);
    }

    #[test]
    fn gif_glides_one_piece_without_leaving_a_copy_at_its_source() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), path, db);
        let game = pgn_reader::Reader::new("1. e4 *".as_bytes())
            .read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap();
        app.show_scratch(game, None);
        app.current = 0;
        let m = parse_san(&shakmaty::Chess::default(), "e4").unwrap();
        for flipped in [false, true] {
            app.flipped = flipped;
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    app.board_image(ui, [false; 6], Some(GifMotion { movement: m, child: 1, progress: 0.5 })).unwrap();
                });
            });
            let centers: Vec<_> = output.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id == app.board_art.pieces.id() => Some(mesh.calc_bounds().center()),
                _ => None,
            }).collect();
            assert_eq!(centers.len(), 32);
            let midpoint = if flipped { egui::pos2(185.0, 135.0) } else { egui::pos2(235.0, 285.0) };
            assert_eq!(centers.last(), Some(&midpoint));
        }
        let castle = Move::Castle { king: Square::E1, rook: Square::H1 };
        assert_eq!(moving_pieces(castle), [Some((Square::H1, Square::F1)), Some((Square::E1, Square::G1))]);
    }

    #[test]
    fn board_image_dialog_keeps_all_options_on_one_line() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), path, db);
        let game = pgn_reader::Reader::new("1. f3 e5 2. g4 Qh4# 0-1".as_bytes())
            .read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap();
        app.show_scratch(game, None);
        app.current = 4;
        app.board_image = true;
        app.image_parts = [true; 6];
        let bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(900.0, 720.0));
        let mut draw = || ctx.run(egui::RawInput { screen_rect: Some(bounds), ..Default::default() }, |ctx| app.board_image_dialog(ctx));
        let _ = draw();
        let _ = draw();
        let output = draw();
        for label in IMAGE_PARTS {
            let text = output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => Some(t),
                _ => None,
            }).unwrap_or_else(|| panic!("missing {label}"));
            assert_eq!(text.galley.rows.len(), 1, "{label}");
            assert!(bounds.contains_rect(text.visual_bounding_rect()), "{label}");
        }
    }

    #[test]
    fn gif_reserves_the_evaluation_column_before_checkmate() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), path, db);
        let game = pgn_reader::Reader::new("1. f3 e5 2. g4 Qh4# 0-1".as_bytes())
            .read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap();
        app.show_scratch(game, None);
        let nodes = [0, 1, 2, 3, 4];
        assert!(!app.image_parts_for([true; 6], &nodes[..4])[4]);
        assert!(!app.image_parts_for([false; 6], &nodes)[4]);
        let parts = app.image_parts_for([true; 6], &nodes);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for node in nodes {
                    app.current = node;
                    assert_eq!(app.board_image(ui, parts, None).unwrap().size(), Vec2::new(494.0, 472.0));
                }
            });
        });

        // The last move goes from unscored to a black win. Halfway through, White has 25% of 400 px.
        app.current = 3;
        let movement = parse_san(app.replay.as_ref().unwrap().nodes[3].position.as_ref().unwrap(), "Qh4#").unwrap();
        let motion = GifMotion { movement, child: 4, progress: 0.5 };
        for flipped in [false, true] {
            app.flipped = flipped;
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    app.board_image(ui, parts, Some(motion)).unwrap();
                });
            });
            let fill = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Rect(r) if r.fill == IVORY && r.rect.width() == 28.0 => Some(r.rect),
                _ => None,
            }).unwrap();
            assert_eq!(fill.height(), 100.0);
            assert_eq!(fill.top(), if flipped { 50.0 } else { 350.0 });
        }
    }

    #[test]
    fn board_image_sizes_to_its_parts_and_copies_the_preview() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), path, db);
        let game = pgn_reader::Reader::new("1. e4 e5 2. Nf3 *".as_bytes()).read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap();
        app.show_scratch(game, None);
        app.current = 3;
        assert!(app.file_item_enabled(&ctx, COPY_IMAGE));
        app.board_art = BoardArt::load(&ctx, Theme::Stone, &app.bookcloth);
        let old_pieces = app.board_art.pieces.clone();
        app.board_art = BoardArt::load(&ctx, Theme::Marble, &app.bookcloth);
        let marble = app.board_art.pieces.id();
        let slate = app.board_art.grain.as_ref().unwrap().id();
        let mut sizes = vec![];
        let preview = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for parts in [[true; 6], [false; 6]] {
                    sizes.push(app.board_image(ui, app.image_parts_for(parts, &[app.current]), None).unwrap().size());
                }
            });
        });
        let mut square_colors = Vec::new();
        let mut pieces = 0;
        for shape in preview.shapes {
            if let egui::Shape::Mesh(mesh) = shape.shape {
                assert_ne!(mesh.texture_id, old_pieces.id());
                if mesh.texture_id == slate {
                    square_colors.push(mesh.vertices[0].color);
                }
                if mesh.texture_id == marble {
                    pieces += 1;
                }
            }
        }
        assert_eq!(pieces, 64);
        assert_eq!(square_colors.len(), 128);
        assert!(square_colors.contains(&Theme::Marble.square_tint(true, false)));
        assert!(square_colors.contains(&Theme::Marble.square_tint(false, true)));
        // No evaluation yet, so no bar; the caption adds a band on top, coordinates a wider binding.
        assert_eq!(sizes, [Vec2::new(444.0, 472.0), Vec2::new(420.0, 420.0)]);

        // Copy renders with OpenGL, which tests lack, so it reports that rather than copying.
        assert_eq!(app.render_board_images(&ctx, [true; 6], 2.0, &[3], |_, _| Ok(())).unwrap_err(), "OpenGL is not available");
    }

    #[test]
    fn practice_panel_fits_a_narrow_notebook_and_aligns_cards_when_wider() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let student = library::add_student(&db, "Alexandra with a very long student name").unwrap();
        let mut app = App::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            path,
            db,
        );
        let game = pgn_reader::Reader::new("1. e4 {Control the center.} e5 {Black matches White.} 2. Nf3 *".as_bytes())
            .read_game(&mut crate::pgn::Parser)
            .unwrap()
            .unwrap()
            .unwrap();
        app.show_scratch(game, None);
        app.start_practice(student, false);
        let practice = app.play.as_mut().unwrap().practice.as_mut().unwrap();
        let first = practice.cards[1].clone().unwrap();
        practice.shown.insert(first);
        practice.score = (4, 45, 1);

        for (width, side_by_side) in [(212.0, false), (278.0, true), (580.0, true)] {
            let bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, 600.0));
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(bounds),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| app.practice_panel(ui));
                },
            );
            let text: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape {
                        Some(text)
                    } else {
                        None
                    }
                })
                .collect();
            for shape in &text {
                assert!(
                    bounds.contains_rect(shape.visual_bounding_rect()),
                    "{:?} overflows at {width}",
                    shape.galley.text()
                );
            }
            let position = |label| {
                text.iter()
                    .find(|text| text.galley.text() == label)
                    .unwrap()
                    .pos
            };
            let (session, game) = (position("This session"), position("This game"));
            assert_eq!(session.y == game.y && session.x < game.x, side_by_side);
            let (playing, random) = (position("Playing White · 1 of 1 lines to go"), position("Random"));
            assert!(random.x > playing.x && (random.y - playing.y).abs() < 20.0, "Random sits at the end of the lines row");
            let cards: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Rect(rect) if rect.fill == PRACTICE_STAT_FILL => Some(rect.rect),
                    _ => None,
                })
                .collect();
            assert_eq!(cards.len(), 2);
            if side_by_side {
                assert_eq!(cards[0].y_range(), cards[1].y_range());
                assert!(
                    cards[0].height() < 125.0,
                    "excess space under the statistics"
                );
            }
            assert!(position("Show move").y < session.y);
        }

        app.moves_height = 620.0;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1080.0, 720.0),
                )),
                ..Default::default()
            },
            |ctx| app.notebook(ctx, false),
        );
        let visible_text = |label| {
            output.shapes.iter().find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text)
                    if text.galley.text() == label
                        && clipped.clip_rect.contains_rect(text.visual_bounding_rect()) =>
                {
                    Some(text.pos.y)
                }
                _ => None,
            })
        };
        assert!(visible_text("Show move").unwrap() < visible_text("Moves & notes").unwrap());
        assert!(visible_text("Control the center.").is_none());
        assert!(visible_text("Black matches White.").is_none());

        let notes = |app: &mut App| {
            ctx.run(Default::default(), |ctx| app.notebook(ctx, false))
                .shapes
                .into_iter()
                .filter_map(|clipped| match clipped.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let play = |app: &mut App, san: &str| {
            let position = app.replay.as_ref().unwrap().nodes[app.current].position.as_ref().unwrap();
            app.play(san.parse::<shakmaty::san::San>().unwrap().to_move(position).unwrap());
        };

        play(&mut app, "e4");
        app.play.as_mut().unwrap().practice.as_mut().unwrap().wait =
            Instant::now() + Duration::from_secs(60);
        let labels = notes(&mut app);
        assert!(labels.iter().any(|label| label == "Control the center."));
        assert!(!labels.iter().any(|label| label == "Black matches White."));

        app.play.as_mut().unwrap().practice.as_mut().unwrap().wait = Instant::now();
        let labels = notes(&mut app);
        assert!(labels.iter().any(|label| label == "Black matches White."));
        assert!(!labels.iter().any(|label| label == "Control the center."));

        play(&mut app, "Nf3");
        let labels = notes(&mut app);
        assert!(!labels.iter().any(|label| label == "Black matches White."));
    }

    #[test]
    fn line_tree_puts_lines_in_columns_previews_hovered_moves_zooms_on_click_and_goes_or_deletes_on_right_click() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), path, db);
        let game = pgn_reader::Reader::new("1. e4 (1. d4 d5) e5 (1... c5 2. Nf3) 2. Nf3 (2. Bc4) *".as_bytes())
            .read_game(&mut crate::pgn::Parser)
            .unwrap()
            .unwrap()
            .unwrap();
        app.show_scratch(game, None);
        app.current = 0;
        let replay = app.replay.as_ref().unwrap();
        let sans = |nodes: &[usize]| nodes.iter().map(|&n| replay.nodes[n].san.clone()).collect::<Vec<_>>();
        let columns = tree_columns(replay, 0);
        let by_column = |column| sans(&(1..replay.nodes.len()).filter(|&n| columns[n] == Some(column)).collect::<Vec<_>>());
        assert_eq!([by_column(0), by_column(1), by_column(2), by_column(3)], [vec!["e4", "e5", "Nf3"], vec!["Bc4"], vec!["c5", "Nf3"], vec!["d4", "d5"]]);
        let d4 = replay.nodes[0].children[1];
        let d5 = replay.nodes[d4].children[0];

        app.line_tree = Some(false);
        let screen = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0)));
        let mut frame = |app: &mut App, events: Vec<egui::Event>| {
            let output = ctx.run(egui::RawInput { screen_rect: screen, events, ..Default::default() }, |ctx| app.line_tree(ctx));
            output.shapes.into_iter().filter_map(|clipped| match clipped.shape {
                egui::Shape::Text(text) => Some((text.galley.text().to_owned(), text.pos + text.galley.size() * 0.5)),
                _ => None,
            }).collect::<Vec<_>>()
        };
        frame(&mut app, vec![]); // A new window's first frame only measures it.
        let texts = frame(&mut app, vec![]);
        for label in ["1.e4", "e5", "2.Nf3", "2.Bc4", "1…c5", "1.d4", "d5"] {
            assert!(texts.iter().any(|t| t.0 == label), "{label} is missing");
        }
        // The leftmost text, so a move's box wins over the preview's line beside the tree.
        let spot = |texts: &[(String, egui::Pos2)], label: &str| texts.iter().filter(|t| t.0 == label).map(|t| t.1).min_by(|a, b| a.x.total_cmp(&b.x)).unwrap();
        let (at, below) = (spot(&texts, "1.d4"), spot(&texts, "d5"));
        assert!((at.x - below.x).abs() < 1.0 && below.y > at.y, "a line runs down its column");

        let click = |pos, button, pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: egui::Modifiers::NONE };
        frame(&mut app, vec![egui::Event::PointerMoved(below), click(below, egui::PointerButton::Secondary, true)]);
        frame(&mut app, vec![click(below, egui::PointerButton::Secondary, false)]);
        let texts = frame(&mut app, vec![]);
        let item = spot(&texts, "Delete from here");
        frame(&mut app, vec![egui::Event::PointerMoved(item), click(item, egui::PointerButton::Primary, true)]);
        frame(&mut app, vec![click(item, egui::PointerButton::Primary, false)]);
        assert_eq!((app.delete_from, app.line_tree), (Some(d5), Some(true)), "right-click asks to delete, the tree stays open");
        app.delete_from = None;

        let texts = frame(&mut app, vec![egui::Event::PointerMoved(at)]);
        assert_eq!(texts.iter().filter(|t| t.0 == "1.d4").count(), 2, "the preview names the hovered line");
        let texts = frame(&mut app, vec![egui::Event::PointerMoved(at + Vec2::new(0.0, 300.0))]);
        assert_eq!(texts.iter().filter(|t| t.0 == "1.d4").count(), 2, "off the moves, the preview keeps the last one");
        let press = |frame: &mut dyn FnMut(&mut App, Vec<egui::Event>) -> Vec<(String, egui::Pos2)>, app: &mut App, at, button| {
            frame(app, vec![egui::Event::PointerMoved(at), click(at, button, true)]);
            frame(app, vec![click(at, button, false)]);
            frame(app, vec![])
        };
        let texts = press(&mut frame, &mut app, at, egui::PointerButton::Primary);
        assert_eq!(app.current, 0, "a click zooms in without leaving the current move");
        assert!(texts.iter().any(|t| t.0 == "d5") && !texts.iter().any(|t| t.0 == "e5"), "only the zoomed move's lines are left");
        let texts = press(&mut frame, &mut app, spot(&texts, "1.d4"), egui::PointerButton::Primary);
        assert!(texts.iter().any(|t| t.0 == "e5"), "clicking the top zooms back out");

        let texts = press(&mut frame, &mut app, spot(&texts, "1.d4"), egui::PointerButton::Secondary);
        press(&mut frame, &mut app, spot(&texts, "Go to this move"), egui::PointerButton::Primary);
        assert_eq!((app.current, app.line_tree), (d4, None));
    }

    #[test]
    fn pieces_glide_from_the_square_they_left_over_the_piece_they_take() {
        let board = |fen: &str| fen.parse::<shakmaty::fen::Fen>().unwrap().into_position::<shakmaty::Chess>(shakmaty::CastlingMode::Standard).unwrap().board().clone();
        let start = board("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1");
        let scandi = board("rnbqkbnr/ppp1pppp/8/3p4/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2");
        let taken = board("rnbqkbnr/ppp1pppp/8/3P4/8/8/PPPP1PPP/RNBQKBNR b KQkq - 0 2");
        let pawn = |color| shakmaty::Piece { color, role: shakmaty::Role::Pawn };
        let mut two = slides(&start, &scandi);
        two.sort_by_key(|s| s.1);
        assert_eq!(two, [(pawn(Color::White), Square::E2, Square::E4, None), (pawn(Color::Black), Square::D7, Square::D5, None)]);
        assert_eq!(slides(&scandi, &taken), [(pawn(Color::White), Square::E4, Square::D5, Some(pawn(Color::Black)))]);
        assert!(slides(&start, &start).is_empty());
    }

    #[test]
    fn branch_arrows_are_numbered_and_their_keys_follow_them() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), path, db);
        let game = pgn_reader::Reader::new("1. e4 (1. d4) (1. c4) e5 *".as_bytes())
            .read_game(&mut crate::pgn::Parser)
            .unwrap()
            .unwrap()
            .unwrap();
        app.show_scratch(game, None);
        app.current = 0;
        let screen = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1080.0, 720.0)));
        let output = ctx.run(egui::RawInput { screen_rect: screen, ..Default::default() }, |ctx| app.board(ctx, false));
        let mut numbers: Vec<_> = output.shapes.iter().filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) if text.galley.job.sections[0].format.color == Color32::WHITE => Some(text.galley.text().to_owned()),
            _ => None,
        }).collect();
        numbers.sort();
        assert_eq!(numbers, ["1", "2", "3"]);

        let press = |app: &mut App, modifiers| {
            let key = egui::Event::Key { key: egui::Key::Num3, physical_key: None, pressed: true, repeat: false, modifiers };
            ctx.run(egui::RawInput { events: vec![key], modifiers, ..Default::default() }, |ctx| app.follow_branch_key(ctx));
        };
        press(&mut app, egui::Modifiers::COMMAND);
        assert_eq!(app.current, 0, "⌘3 is a panel's shortcut, not a branch");
        press(&mut app, egui::Modifiers::NONE);
        let c4 = app.replay.as_ref().unwrap().nodes[0].children[2];
        assert_eq!(app.current, c4);
        press(&mut app, egui::Modifiers::NONE);
        assert_eq!(app.current, c4, "no branch after 1.c4");
    }

    #[test]
    fn continuous_analysis_waits_after_its_search_finishes_until_the_position_changes() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = library::open(&path).unwrap();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), path, db);
        app.engine_path = Some("/nonexistent/stockfish".into());
        (app.continuous, app.analysis_done) = (true, true);
        app.start_continuous_analysis(&ctx, Some(shakmaty::Chess::default()));
        assert!(app.analysis.is_none(), "max depth reached here: no new search");
        app.analysis_position = Some((1, 1));
        app.position_changed();
        app.start_continuous_analysis(&ctx, Some(shakmaty::Chess::default()));
        assert!(app.analysis.is_some(), "a new position searches again");
    }

    #[test]
    fn practice_action_accepts_click_and_shortcut_only_when_available() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        fonts.families.insert(
            egui::FontFamily::Name("bold".into()),
            fonts.families[&egui::FontFamily::Proportional].clone(),
        );
        ctx.set_fonts(fonts);

        let frame = |can_show, modifiers, events| {
            let mut shown = false;
            let _ = ctx.run(
                egui::RawInput {
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            shown = practice_action(ui, "Your move", can_show);
                        });
                },
            );
            shown
        };
        let pos = egui::pos2(35.0, 25.0);
        let click = || {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let cmd = egui::Modifiers {
            command: true,
            mac_cmd: true,
            ..Default::default()
        };
        let shortcut = || {
            vec![egui::Event::Key {
                key: egui::Key::I,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: cmd,
            }]
        };
        frame(true, egui::Modifiers::NONE, vec![]);
        assert!(frame(true, egui::Modifiers::NONE, click()));
        assert!(frame(true, cmd, shortcut()));
        frame(false, egui::Modifiers::NONE, vec![]);
        assert!(!frame(false, egui::Modifiers::NONE, click()));
        assert!(!frame(false, cmd, shortcut()));
    }

    #[test]
    fn practice_shows_new_moves_with_an_arrow_then_plays_the_line_again_from_memory() {
        let book = pgn_reader::Reader::new("1. e4 e5 2. Nf3 *".as_bytes()).read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap().replay().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = library::open(&dir.path().join("db")).unwrap();
        let anna = library::add_student(&db, "Anna").unwrap();
        let mut p = Practice::new((anna, "Anna".into()), Color::White, book, Default::default(), HashMap::new(), false, false);
        let (mut game, mut clock, mut at) = (Game::default(), Instant::now(), 0);
        let mut board = game.replay().unwrap();
        macro_rules! step { () => {{ clock += Duration::from_secs(5); p.step(&mut game, &mut board, &mut at, clock).unwrap() }} }
        macro_rules! try_move { ($san:expr) => {{
            let movement = $san.parse::<shakmaty::san::San>().unwrap().to_move(board.nodes[at].position.as_ref().unwrap()).unwrap();
            p.try_move(&db, &mut game, &mut board, &mut at, movement, clock).unwrap();
        }} }
        let hint = |p: &Practice| p.hint().map(|m| m.to_uci(shakmaty::CastlingMode::Standard).to_string());

        step!();
        assert_eq!(hint(&p).as_deref(), Some("e2e4"));
        try_move!("d4");
        assert!(p.feedback.contains("Follow the arrow") && p.score == (0, 0, 0), "a wrong move along the arrow isn't a mistake");
        try_move!("e4");
        step!();
        assert_eq!(hint(&p).as_deref(), Some("g1f3"));
        try_move!("Nf3");
        assert!(p.feedback.contains("again without arrows"));
        assert!(library::practice_record(&db, anna).unwrap().is_empty(), "moves played along the arrow aren't answers");

        // The same line again, from the start, with no arrows; now the answers count.
        step!();
        assert_eq!((p.line, p.todo.as_slice()), (0, [0].as_slice()));
        while p.rewinding {
            step!();
        }
        assert_eq!(at, 0);
        assert!(p.your_turn() && p.hint().is_none());
        try_move!("e4");
        step!();
        try_move!("Nf3");
        assert_eq!((p.score, p.todo.len()), ((1, 2, 0), 0));
        assert_eq!(library::practice_record(&db, anna).unwrap().len(), 2);
    }

    #[test]
    fn practice_counts_a_miss_once_then_goes_back_for_it_and_on_to_new_lines() {
        let pgn = "1. e4 e5 (1... c5 2. Nf3) 2. Nf3 (2. Bc4) Nc6 3. Bc4 *";
        let book = pgn_reader::Reader::new(pgn.as_bytes()).read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap().replay().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = library::open(&dir.path().join("db")).unwrap();
        let anna = library::add_student(&db, "Anna").unwrap();
        let mut p = Practice::new((anna, "Anna".into()), Color::White, book, Default::default(), HashMap::new(), false, false);
        p.shown = p.cards.iter().flatten().cloned().collect(); // as if every new move's arrow was seen already
        assert_eq!(p.lines.len(), 3);
        let mut game = Game::default();
        let mut board = game.replay().unwrap();
        let mut at = 0;
        // Each step is a few seconds on, past any wait.
        let mut clock = Instant::now();
        macro_rules! step { () => {{ clock += Duration::from_secs(5); p.step(&mut game, &mut board, &mut at, clock).unwrap() }} }
        macro_rules! try_move { ($san:expr) => {{
            let movement = $san.parse::<shakmaty::san::San>().unwrap().to_move(board.nodes[at].position.as_ref().unwrap()).unwrap();
            p.try_move(&db, &mut game, &mut board, &mut at, movement, clock).unwrap();
        }} }
        let shown = |board: &Replay, at: usize| board.nodes[at].san.clone();

        step!();
        assert!(p.your_turn());
        try_move!("d4");
        try_move!("d4");
        assert_eq!((at, p.score), (0, (0, 0, 1)), "a wrong move stays off the board and counts once");
        assert_eq!(p.sound.take(), Some("Basso"));
        try_move!("e4");
        step!();
        assert_eq!(shown(&board, at), "e5", "the opponent answers from the book");
        try_move!("Bc4");
        assert_eq!((shown(&board, at).as_str(), p.score), ("e5", (0, 0, 1)), "another line's move is not a mistake");
        assert!(p.feedback.contains("in the book too"));
        p.sound = None;
        try_move!("Nf3");
        step!();
        try_move!("Bc4");
        assert!(p.expected().is_none() && p.feedback.starts_with("Line complete — 1 mistake"));
        assert_eq!(p.sound, None, "no cheer for a line with a mistake");

        // The missed 1.e4 is due again, so the next line (2.Bc4) goes all the way back for it.
        step!();
        assert_eq!((p.line, p.score.0), (1, 1));
        while p.rewinding {
            step!();
        }
        assert_eq!(at, 0);
        try_move!("e4");
        step!();
        try_move!("Bc4");
        assert_eq!((p.score, p.sound.take()), ((2, 4, 1), Some("Glass")));
        assert_eq!(board.nodes[board.nodes[1].children[0]].children.len(), 2, "the second line is a variation on the practice board");

        // Now the Sicilian: nothing in it is due before 1...c5, so it goes back only to 1.e4.
        step!();
        assert_eq!(p.line, 2);
        while p.rewinding {
            step!();
        }
        assert_eq!(shown(&board, at), "e4");
        step!();
        assert_eq!(shown(&board, at), "c5");
        assert!(p.your_turn());

        let record = library::practice_record(&db, anna).unwrap();
        assert_eq!(record.len(), 4);
        let e4 = record.iter().find(|(k, _)| k.1 == "e2e4").unwrap().1;
        assert_eq!((e4.mistakes, e4.level, e4.reviews), (1, 1, 2), "missed once, then right on the next line");

        // The Sicilian is done; the main line, where 1.e4 was missed, comes back once more, then all is done.
        try_move!("Nf3");
        assert_eq!(p.todo, [0]);
        step!();
        while p.rewinding {
            step!();
        }
        step!();
        try_move!("Nf3");
        step!();
        try_move!("Bc4");
        assert!(p.todo.is_empty() && p.feedback.starts_with("All lines done"));
        let done = (p.line, at, board.nodes.len());
        step!();
        step!();
        assert_eq!((p.line, at, board.nodes.len()), done, "nothing goes on once every line is done");
    }

    #[test]
    fn scoresheet_breaks_rows_for_side_lines_and_comments_and_continues_into_analysis() {
        // 1. e4 (1. d4) e5 (1... c5 2. Nf3) 2. Nf3 {Develops.} Nc6, then the reader's 3. Bb5.
        let m = |san: &str| Token::Move(san.into());
        let mut game = Game::default();
        game.tokens = vec![m("e4"), Token::Open, m("d4"), Token::Close, m("e5"), Token::Open, m("c5"), m("Nf3"), Token::Close, m("Nf3"), Token::Comment("Develops.".into()), m("Nc6")];
        game.study.push(crate::pgn::StudyMove { parent: 4, san: "Bb5".into() });
        let mut notes = crate::pgn::Notes::new();
        game.move_comments_into(&mut notes);
        let replay = game.replay().unwrap();
        assert_eq!(
            scoresheet(&replay, &notes),
            [
                Entry::Row(1, Some(1), None),
                Entry::Branches(0, Some(1)),
                Entry::Row(1, None, Some(2)),
                Entry::Branches(1, Some(2)),
                Entry::Row(2, Some(3), None),
                Entry::Comment(3),
                Entry::Row(2, None, Some(4)),
                Entry::Row(3, Some(8), None),
            ]
        );
    }

    #[test]
    fn study_rows_follow_the_chosen_branch_from_a_black_to_move_fen() {
        let mut game = Game::default();
        game.tags = vec![("FEN".into(), "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 12".into())];
        let m = |san: &str| Token::Move(san.into());
        game.tokens = vec![m("e5"), Token::Open, m("c5"), m("Nf3"), Token::Close, m("Bc4")];
        let replay = game.replay().unwrap();
        let branches = &replay.nodes[0].children;
        for &id in branches {
            let reply = replay.next(id).unwrap();
            assert_eq!(study_rows(&replay, id), [
                Entry::Row(12, None, Some(id)), Entry::Row(13, Some(reply), None),
            ]);
        }
        assert_eq!(branches.len(), 2);
    }

    #[test]
    fn board_editor_placement_clears_stale_rights() {
        let mut editor = BoardEditor { setup: Setup::initial(), piece: None };
        editor.setup.ep_square = Some(Square::E3);
        editor.setup.halfmoves = 12;
        editor.place(Square::H1, None);
        assert_eq!(editor.setup.board.piece_at(Square::H1), None);
        assert!(!editor.setup.castling_rights.contains(Square::H1));
        assert!(editor.setup.castling_rights.contains(Square::A1));
        assert_eq!(editor.setup.ep_square, None);
        assert_eq!(editor.setup.halfmoves, 0);
        editor.place(Square::H1, Some(Color::White.rook()));
        assert!(!editor.setup.castling_rights.contains(Square::H1));
        editor.place(Square::E1, Some(Color::White.queen()));
        assert!(!editor.setup.castling_rights.contains(Square::A1));
        assert!(editor.setup.castling_rights.contains(Square::A8));
        assert!(editor.setup.castling_rights.contains(Square::H8));
    }

    #[test]
    fn board_editor_rejects_invalid_positions_and_exports_a_playable_setup() {
        let mut editor = BoardEditor { setup: Setup::empty(), piece: None };
        let validate = |setup: &Setup| setup.clone().position::<shakmaty::Chess>(shakmaty::CastlingMode::Standard).map_err(|e| e.to_string());
        assert!(validate(&editor.setup).is_err());
        editor.place(Square::E1, Some(Color::White.king()));
        editor.place(Square::E8, Some(Color::Black.king()));
        editor.place(Square::A8, Some(Color::White.pawn()));
        assert!(validate(&editor.setup).is_err());
        editor.place(Square::A8, None);
        editor.place(Square::E2, Some(Color::Black.king()));
        assert!(validate(&editor.setup).is_err());
        editor.place(Square::E2, None);
        editor.place(Square::D4, Some(Color::Black.pawn()));
        editor.place(Square::E4, Some(Color::White.pawn()));
        editor.setup.turn = Color::Black;
        editor.setup.ep_square = Some(Square::E3);
        editor.setup.fullmoves = std::num::NonZeroU32::new(20).unwrap();
        let position = validate(&editor.setup).unwrap();
        let fen = Fen::from_position(&position, EnPassantMode::Legal).to_string();
        assert_eq!(fen, "4k3/8/8/8/3pP3/8/8/4K3 b - e3 0 20");
        let mut game = Game::default();
        game.set_tag("SetUp", "1".into());
        game.set_tag("FEN", fen.clone());
        let mut replay = game.replay().unwrap();
        let movement = "dxe3".parse::<shakmaty::san::San>().unwrap().to_move(&position).unwrap();
        game.play(&mut replay, 0, movement).unwrap();
        let exported = game.export_as_game(&Default::default()).unwrap();
        let imported = pgn_reader::Reader::new(exported.as_bytes()).read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap();
        assert_eq!(imported.tag("FEN"), fen);
        assert_eq!(imported.mainline_positions().unwrap().len(), 2);
    }

    #[test]
    fn stepping_back_against_the_computer_lands_on_the_players_turn() {
        let mut game = Game::default();
        let mut replay = game.replay().unwrap();
        let mut id = 0;
        for san in ["e4", "e5", "Nf3", "Nc6"] {
            let position = replay.nodes[id].position.clone().unwrap();
            id = game.play(&mut replay, id, san.parse::<shakmaty::san::San>().unwrap().to_move(&position).unwrap()).unwrap();
        }
        assert_eq!(step_back(&replay, 4, None), 3);
        assert_eq!(step_back(&replay, 4, Some(Color::White)), 2);
        assert_eq!(step_back(&replay, 3, Some(Color::White)), 2);
        // Black has no earlier turn than after 1.e4, so stepping back reaches the start.
        assert_eq!(step_back(&replay, 1, Some(Color::Black)), 0);
    }

    #[test]
    fn evaluation_bar_handles_unknown_scores_advantages_and_mates() {
        let position = shakmaty::Chess::default();
        assert!(evaluation_bar_value(&position, None).is_none());
        assert!(evaluation_bar_value(&position, Some("NaN")).is_none());
        assert!(evaluation_bar_value(&position, Some("Checkmate")).is_none());
        assert_eq!(
            evaluation_bar_value(&position, Some("0.00")),
            Some((0.5, "0.0".into()))
        );
        let white = evaluation_bar_value(&position, Some("+3.00")).unwrap();
        let black = evaluation_bar_value(&position, Some("-3.00")).unwrap();
        assert!(white.0 > 0.5 && black.0 < 0.5);
        assert!((white.0 + black.0 - 1.0).abs() < 1e-6);
        assert_eq!(white.1, "+3.0");
        assert_eq!(
            evaluation_bar_value(&position, Some("Mate +3")),
            Some((1.0, "M3".into()))
        );
        assert_eq!(
            evaluation_bar_value(&position, Some("Mate -2")),
            Some((0.0, "-M2".into()))
        );
        let game = pgn_reader::Reader::new("1. f3 e5 2. g4 Qh4# 0-1".as_bytes())
            .read_game(&mut crate::pgn::Parser)
            .unwrap()
            .unwrap()
            .unwrap();
        let positions = game.mainline_positions().unwrap();
        assert_eq!(
            evaluation_bar_value(&positions.last().unwrap().1, None),
            Some((0.0, "0-1".into()))
        );
        let draw = "4k3/8/8/8/8/8/8/4K3 w - - 0 1"
            .parse::<Fen>()
            .unwrap()
            .into_position(shakmaty::CastlingMode::Standard)
            .unwrap();
        assert_eq!(evaluation_bar_value(&draw, None), Some((0.5, "½".into())));
    }

    #[test]
    fn sounds_follow_single_moves_forward_and_back() {
        let game = pgn_reader::Reader::new(include_str!("../fixtures/sample.pgn").as_bytes())
            .read_game(&mut crate::pgn::Parser)
            .unwrap()
            .unwrap()
            .unwrap();
        let replay = game.replay().unwrap();
        let line = replay.line(0);
        assert_eq!(
            move_sound(&replay, line[0], line[1]),
            Some(BoardSound::Placement)
        );
        assert_eq!(
            move_sound(&replay, line[6], line[7]),
            Some(BoardSound::Capture)
        );
        assert_eq!(
            move_sound(&replay, line[20], line[21]),
            Some(BoardSound::Capture)
        );
        assert_eq!(
            move_sound(&replay, line[32], line[33]),
            Some(BoardSound::Placement)
        );
        assert_eq!(move_sound(&replay, line[1], line[0]), Some(BoardSound::Slide));
        assert_eq!(move_sound(&replay, line[2], line[0]), None);
        assert_eq!(move_sound(&replay, line[0], line[2]), None);
    }

    #[test]
    fn bundled_board_recordings_decode() {
        for cue in [BoardSound::Placement, BoardSound::Capture, BoardSound::Slide] {
            let sound = cue.load().expect("embedded chess recording should decode");
            let duration = sound.duration();
            assert!(duration > 0.0 && duration < 0.4);
        }
    }

    #[test]
    fn castling_uses_the_kings_destination_square() {
        assert_eq!(
            move_destination(Move::Castle {
                king: Square::E1,
                rook: Square::H1
            }),
            Square::G1
        );
        assert_eq!(
            move_destination(Move::Castle {
                king: Square::E8,
                rook: Square::A8
            }),
            Square::C8
        );
    }
}

const EVENT_ROW_HEIGHT: f32 = 58.0;
const CARD_SAGE: Color32 = Color32::from_rgb(106, 135, 108);

fn library_search(ui: &mut egui::Ui, query: &mut String, events: bool) -> egui::Response {
    let placeholder = if events {
        "Search events…"
    } else if ui.available_width() < 255.0 {
        "Search games…"
    } else {
        "Search players, events, notes…"
    };
    let response = ui.add(egui::TextEdit::singleline(query)
        .id_salt(("library search", events))
        .hint_text(RichText::new(placeholder).color(MUTED))
        .desired_width(f32::INFINITY)
        .margin(egui::Margin { left: 35, right: 9, top: 9, bottom: 9 }));
    let center = response.rect.left_center() + Vec2::new(16.0, -1.0);
    let stroke = egui::Stroke::new(1.35_f32, MUTED);
    ui.painter().circle_stroke(center, 4.4, stroke);
    ui.painter().line_segment([center + Vec2::splat(3.2), center + Vec2::splat(6.5)], stroke);
    response
}

fn library_tab(ui: &mut egui::Ui, width: f32, favourites: bool, selected: bool) -> egui::Response {
    let label = if favourites { "Favourites" } else { "All games" };
    let mut text = egui::text::LayoutJob::default();
    if favourites {
        text.append("★ ", 0.0, egui::TextFormat::simple(egui::FontId::proportional(15.0), LIBRARY_GOLD));
    }
    text.append(label, 0.0, egui::TextFormat::simple(
        if selected { desk_bold(14.0) } else { egui::FontId::proportional(14.0) },
        if selected { INK } else { MUTED },
    ));
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 36.0), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, label));
    let painter = ui.painter();
    if selected || response.hovered() || response.has_focus() {
        painter.rect_filled(rect, 3, LIBRARY_CARD);
    }
    let text = painter.layout_job(text);
    painter.galley(rect.center() - text.size() / 2.0, text, INK);
    let stroke = if selected || response.has_focus() {
        egui::Stroke::new(2.0_f32, INK)
    } else {
        egui::Stroke::new(1.0_f32, LIBRARY_RULE)
    };
    painter.hline(rect.x_range(), rect.bottom() - 1.0, stroke);
    response
}

fn library_source(ui: &mut egui::Ui, selected: &mut String, sources: &[(String, i64)]) -> bool {
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = Vec2::new(12.0, 8.0);
        egui::ComboBox::from_id_salt("library source")
            .width(ui.available_width())
            .selected_text(if selected.is_empty() { "All PGN files" } else { selected.as_str() })
            .truncate()
            .icon(|ui, rect, _, _| {
                let center = rect.center();
                ui.painter().add(egui::Shape::line(vec![
                    center + Vec2::new(-4.0, -2.0), center + Vec2::new(0.0, 2.0), center + Vec2::new(4.0, -2.0),
                ], egui::Stroke::new(1.4_f32, MUTED)));
            })
            .show_ui(ui, |ui| {
                if ui.selectable_label(selected.is_empty(), "All PGN files").clicked() {
                    changed = !selected.is_empty();
                    selected.clear();
                }
                for (source, count) in sources {
                    if ui.add(egui::Button::selectable(selected == source, format!("{source} · {count}")).truncate())
                        .on_hover_text(source).clicked()
                    {
                        changed = selected != source;
                        selected.clone_from(source);
                    }
                }
            });
    });
    changed
}

fn library_filter_chip(ui: &mut egui::Ui, kind: &str, value: &str) -> bool {
    let label = format!("{kind}: {value}");
    ui.add(egui::Button::new(RichText::new(&label).size(12.0))
        .right_text("×")
        .fill(LIBRARY_SELECTION)
        .truncate())
        .on_hover_text(format!("Clear {label}"))
        .clicked()
}

fn paint_library_row(painter: &egui::Painter, response: &egui::Response, selected: bool) {
    let rect = response.rect;
    if selected || response.hovered() {
        let fill = if selected { LIBRARY_SELECTION } else { Color32::from_rgb(241, 238, 230) };
        painter.rect_filled(rect.shrink2(Vec2::new(0.0, 1.0)), 5, fill);
    }
    if selected {
        painter.vline(rect.left() + 1.0, rect.top() + 5.0..=rect.bottom() - 5.0, egui::Stroke::new(2.0_f32, GREEN));
    }
    if response.has_focus() {
        painter.rect_stroke(rect.shrink(1.0), 5, egui::Stroke::new(1.0_f32, GREEN), egui::StrokeKind::Inside);
    }
    painter.hline(rect.x_range(), rect.bottom(), egui::Stroke::new(1.0_f32, LIBRARY_RULE));
}

fn event_row(ui: &mut egui::Ui, event: &library::EventRow, selected: bool) -> egui::Response {
    let name = event_name(&event.name);
    let first = event.first.as_deref().and_then(pretty_date);
    let last = event.last.as_deref().and_then(pretty_date);
    let dates = match (first, last) {
        (Some(first), Some(last)) if first != last => format!("{first} – {last}"),
        (Some(date), _) | (_, Some(date)) => date,
        _ => "Date unknown".into(),
    };
    let unit = if event.games == 1 { "game" } else { "games" };
    let count = format!("{} {unit}", event.games);
    let details = || format!("{name}\n{dates} · {count}");
    let width = ui.available_width();
    let (_, rect) = ui.allocate_space(Vec2::new(width, EVENT_ROW_HEIGHT));
    let response = ui.interact(rect, ui.make_persistent_id(("event", &event.name)), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, details()));
    let painter = ui.painter();
    paint_library_row(painter, &response, selected);

    let left = rect.left() + 9.0;
    let right = rect.right() - 9.0;
    let title = card_text(painter, name, 13.5, INK, right - left, 2);
    let count = card_text(painter, &count, 11.0, GREEN, 90.0, 1);
    let count_x = right - count.size().x;
    let dates = card_text(painter, &dates, 11.0, MUTED, count_x - left - 8.0, 1);
    let truncated = title.elided || dates.elided;
    let meta_y = rect.bottom() - dates.size().y - 5.0;
    painter.galley(egui::pos2(left, rect.top() + 5.0), title, INK);
    painter.galley(egui::pos2(left, meta_y), dates, MUTED);
    painter.galley(egui::pos2(count_x, meta_y), count, GREEN);
    if truncated { response.on_hover_text(details()) } else { response }
}

fn card_text(
    painter: &egui::Painter,
    text: &str,
    size: f32,
    color: Color32,
    max_width: f32,
    max_rows: usize,
) -> Arc<egui::Galley> {
    card_text_in(painter, text, egui::FontId::proportional(size), color, max_width, max_rows)
}

fn card_text_in(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: Color32,
    max_width: f32,
    max_rows: usize,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(text.to_owned(), egui::TextFormat::simple(font, color));
    job.wrap.max_width = max_width;
    job.wrap.max_rows = max_rows;
    job.break_on_newline = false;
    painter.layout_job(job)
}

fn paint_list_card(painter: &egui::Painter, response: &egui::Response, selected: bool) {
    let rect = response.rect;
    let (fill, border) = if selected {
        (Color32::from_rgb(221, 231, 210), CARD_SAGE)
    } else if response.hovered() {
        (Color32::from_rgb(255, 249, 238), BEVEL)
    } else {
        (PAPER, FOLD)
    };
    let border = if response.has_focus() { GREEN } else { border };
    painter.rect(
        rect,
        7,
        fill,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if selected {
        let accent = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 2.0, rect.center().y),
            Vec2::new(3.0, rect.height() - 16.0),
        );
        painter.rect_filled(accent, 2, GREEN);
    }
}

fn jump_card(ui: &mut egui::Ui, row: &library::Row, selected: bool) -> egui::Response {
    let name = if row.title.is_empty() {
        format!("{}  —  {}", row.white, row.black)
    } else {
        row.title.clone()
    };
    let date = pretty_date(&row.date);
    let path = row.folder_path.as_deref();
    let details = || {
        [Some(name.as_str()), date.as_deref(), path, Some(row.event.as_str())]
            .into_iter()
            .flatten()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let width = ui.available_width();
    let (_, rect) = ui.allocate_space(Vec2::new(width, if path.is_some() { 46.0 } else { 32.0 }));
    let response = ui.interact(rect, ui.make_persistent_id(("jump", row.id)), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, details())
    });
    let painter = ui.painter();
    paint_list_card(painter, &response, selected);
    let left = rect.left() + 12.0;
    let right = rect.right() - 12.0;
    let title_y = rect.top() + if path.is_some() { 15.0 } else { rect.height() / 2.0 };
    let mut title_right = right;
    if let Some(date) = date.as_deref() {
        let date = card_text(painter, date, 11.0, MUTED, (width * 0.3).min(100.0), 1);
        let size = date.size();
        title_right -= size.x + 12.0;
        painter.galley(egui::pos2(right - size.x, title_y - size.y / 2.0), date, MUTED);
    }
    let title = card_text(painter, &name, 14.0, INK, title_right - left, 1);
    painter.galley(egui::pos2(left, title_y - title.size().y / 2.0), title, INK);
    if let Some(path) = path {
        let breadcrumb = card_text(painter, path, 11.5, GREEN, right - left, 1);
        painter.galley(egui::pos2(left, rect.top() + 25.0), breadcrumb, GREEN);
    }
    response.on_hover_text(details())
}

fn game_row(ui: &mut egui::Ui, row: &library::Row, selected: bool) -> egui::Response {
    let display_name = |name: &str| !name.trim_matches([' ', '?']).is_empty();
    let white = if display_name(&row.white) { row.white.as_str() } else { "?" };
    let black = if display_name(&row.black) { row.black.as_str() } else { "?" };
    let titled = !row.title.is_empty();
    let show_names = !titled || white != "?" || black != "?";
    let date = pretty_date(&row.date);
    let year = row.date.split('.').next().filter(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()));
    // A card without players is a study; its line count is stored, not worked out here.
    let lines = (white == "?" && black == "?" && row.lines > 0)
        .then(|| format!("{} line{}", row.lines, if row.lines == 1 { "" } else { "s" }));
    let meta = [lines.as_deref(), year, display_name(&row.eco).then_some(row.eco.as_str())]
        .into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let score = match row.result.as_str() {
        "1/2-1/2" => "½–½",
        "*" | "?" => "",
        score => score,
    };
    let width = ui.available_width();
    let height = 86.0 + if titled && show_names { 20.0 } else { 0.0 };
    let (_, rect) = ui.allocate_space(Vec2::new(width, height));
    let response = ui.interact(rect, ui.make_persistent_id(row.id), egui::Sense::click());
    let details = || {
        [
            Some(row.title.as_str()),
            row.starred.then_some("Favourite"),
            show_names.then_some(white),
            show_names.then_some(black),
            Some(row.event.as_str()),
            date.as_deref(),
            Some(row.eco.as_str()),
            Some(row.result.as_str()),
            (!row.labels.is_empty()).then(|| row.labels.join(", ")).as_deref(),
        ]
        .into_iter().flatten().filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n")
    };
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, details()));
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let painter = ui.painter();
    let fill = if selected { LIBRARY_SELECTION } else if response.hovered() { LIBRARY_FIELD } else { LIBRARY_CARD };
    let border = if selected || response.has_focus() { GREEN } else { LIBRARY_RULE };
    painter.rect(rect, 6, fill, egui::Stroke::new(1.2_f32, border), egui::StrokeKind::Inside);

    let left = rect.left() + 13.0;
    let right = rect.right() - 13.0;
    let top = rect.top() + 12.0;
    let star = if row.starred { "★" } else { "☆" };
    let star_color = if row.starred { LIBRARY_GOLD } else { MUTED.gamma_multiply(0.55) };
    painter.text(egui::pos2(right, top + 9.0), egui::Align2::RIGHT_CENTER, star, egui::FontId::proportional(17.0), star_color);
    let mut first_line_end = right - 22.0;
    if !score.is_empty() {
        let text = card_text_in(painter, score, desk_bold(12.0), INK, width * 0.25, 1);
        let badge = egui::Rect::from_min_size(
            egui::pos2(first_line_end - text.size().x - 12.0, top),
            Vec2::new(text.size().x + 12.0, 19.0),
        );
        painter.rect(badge, 4, Color32::from_white_alpha(64), egui::Stroke::new(1.0_f32, Color32::from_black_alpha(52)), egui::StrokeKind::Inside);
        painter.galley(badge.center() - text.size() / 2.0, text, INK);
        first_line_end = badge.left() - 6.0;
    }
    if titled {
        let title = card_text(painter, &row.title, 14.5, INK, first_line_end - left, 1);
        painter.galley(egui::pos2(left, top), title, INK);
    }
    if show_names {
        let y = top + if titled { 20.0 } else { 0.0 };
        for (name, y, end, marker) in [
            (white, y, if titled { right } else { first_line_end }, LIBRARY_FIELD),
            (black, y + 20.0, right, INK),
        ] {
            let text = card_text(painter, name, 14.5, INK, end - left - 15.0, 1);
            painter.circle(egui::pos2(left + 4.0, y + text.size().y / 2.0), 3.4, marker, egui::Stroke::new(1.45_f32, INK));
            painter.galley(egui::pos2(left + 15.0, y), text, INK);
        }
    }
    let meta = card_text(painter, &meta, 12.5, MUTED, width * 0.45, 1);
    let meta_left = right - meta.size().x;
    let y = rect.bottom() - 27.0;
    if display_name(&row.event) {
        let event = card_text(painter, &row.event, 12.5, MUTED, meta_left - left - 6.0, 1);
        painter.galley(egui::pos2(left, y), event, MUTED);
    }
    painter.galley(egui::pos2(meta_left, y), meta, MUTED);
    response.on_hover_text(details())
}

#[cfg(test)]
#[test]
fn library_game_card_stacks_players_and_keeps_metadata_visible() {
    let row = library::Row {
        id: 1,
        title: String::new(),
        white: "Valainis, Alberts".into(),
        black: "Zavalnijs, Grigorijs".into(),
        event: "2026. gada Latvijas jauniešu čempionāts blicā".into(),
        date: "2026.11.29".into(),
        eco: "B01".into(),
        result: "1/2-1/2".into(),
        starred: true,
        lines: 1,
        labels: vec!["Review".into()],
        folder_path: None,
    };
    for width in [196.0, 262.0, 600.0] {
        let ctx = egui::Context::default();
        Font::Inter.apply(&ctx);
        let mut rect = egui::Rect::NOTHING;
        let output = ctx.run(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, 200.0))),
            ..Default::default()
        }, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                rect = game_row(ui, &row, true).rect;
            });
        });
        assert_eq!(rect.width(), width);
        assert_eq!(rect.height(), 86.0);
        let text: Vec<_> = output.shapes.iter().filter_map(|shape| {
            if let egui::Shape::Text(text) = &shape.shape { Some(text) } else { None }
        }).collect();
        assert_eq!(text.len(), 6);
        let white = text.iter().find(|t| t.galley.text() == row.white).unwrap();
        let black = text.iter().find(|t| t.galley.text() == row.black).unwrap();
        assert_eq!(white.pos.x, black.pos.x);
        assert!(white.pos.y < black.pos.y);
        assert!(text.iter().any(|text| text.galley.text() == "2026 · B01" && !text.galley.elided));
        for (index, shape) in text.iter().enumerate() {
            let bounds = shape.visual_bounding_rect();
            assert!(rect.contains_rect(bounds), "{:?} escapes the row", shape.galley.text());
            for other in &text[index + 1..] {
                assert!(!bounds.intersects(other.visual_bounding_rect()), "{:?} overlaps {:?}", shape.galley.text(), other.galley.text());
            }
        }
    }
}

/// Event, date and result under the game's heading, leaving out what PGN marks unknown; a titled game adds its players.
fn workspace_subtitle(game: &Game) -> String {
    let known = |s: &str| !s.trim_matches([' ', '?']).is_empty();
    let players = (!game.tag("Title").is_empty() && (known(game.tag("White")) || known(game.tag("Black"))))
        .then(|| format!("{} — {}", game.tag("White"), game.tag("Black")));
    let event = known(game.tag("Event")).then(|| game.tag("Event").to_owned());
    let result = (!matches!(game.tag("Result"), "" | "*")).then(|| game.tag("Result").to_owned());
    [players, event, pretty_date(game.tag("Date")), result].into_iter().flatten().collect::<Vec<_>>().join("  ·  ")
}

#[cfg(test)]
#[test]
fn subtitle_leaves_out_unknowns() {
    let mut game = Game::default();
    game.tags = vec![("Title".into(), "Bird trap".into()), ("White".into(), "?".into()), ("Black".into(), "?".into()), ("Event".into(), "?".into()), ("Date".into(), "????.??.??".into()), ("Result".into(), "*".into())];
    assert_eq!(workspace_subtitle(&game), "");
    game.set_tag("Event", "Blitz".into());
    game.set_tag("Date", "2026.11.14".into());
    game.set_tag("Result", "1-0".into());
    assert_eq!(workspace_subtitle(&game), "Blitz  ·  14 Nov 2026  ·  1-0");
}

/// An event's display name; PGN leaves unknown events blank or "?".
fn event_name(name: &str) -> &str {
    if name.trim_matches([' ', '?']).is_empty() { "(No event)" } else { name }
}

/// A PGN date ("2026.11.07", "2026.11.??", "2026.??.??") as "7 Nov 2026", "Nov 2026" or "2026"; None when the year is unknown.
fn pretty_date(date: &str) -> Option<String> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let mut parts = date.split('.').map(|p| p.parse::<usize>().ok());
    let year = parts.next()??;
    let month = parts.next().flatten().filter(|m| (1..=12).contains(m));
    let day = parts.next().flatten().filter(|_| month.is_some());
    Some(match (day, month) {
        (Some(day), Some(month)) => format!("{day} {} {year}", MONTHS[month - 1]),
        (_, Some(month)) => format!("{} {year}", MONTHS[month - 1]),
        _ => year.to_string(),
    })
}

/// Keep only one full board while rendering. A long game has hundreds of intermediate frames.
#[derive(Default)]
struct GifFrames {
    previous: Option<egui::ColorImage>,
    patches: Vec<GifPatch>,
}

struct GifPatch {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    delay: u16,
    rgba: Vec<u8>,
}

impl GifFrames {
    fn push(&mut self, image: egui::ColorImage, delay: u16) -> Result<(), String> {
        let [w, h] = image.size;
        let previous = self.previous.as_ref();
        if previous.is_some_and(|p| p.size != image.size) {
            return Err("GIF frame dimensions differ".into());
        }
        let same = |i: usize| previous.is_some_and(|p| p.pixels[i] == image.pixels[i]);
        let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
        for y in 0..h {
            let row = y * w..(y + 1) * w;
            if previous.is_some_and(|p| p.pixels[row.clone()] == image.pixels[row.clone()]) {
                continue;
            }
            for x in 0..w {
                if !same(y * w + x) {
                    (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                }
            }
        }
        if x0 >= x1 {
            // Nothing changed: one transparent pixel still holds the delay.
            (x0, y0, x1, y1) = (0, 0, 1, 1);
        }
        let mut rgba = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
        for y in y0..y1 {
            for x in x0..x1 {
                let i = y * w + x;
                rgba.extend_from_slice(&if same(i) { [0; 4] } else { image.pixels[i].to_array() });
            }
        }
        self.patches.push(GifPatch {
            left: x0 as u16, top: y0 as u16, width: (x1 - x0) as u16, height: (y1 - y0) as u16, delay, rgba,
        });
        self.previous = Some(image);
        Ok(())
    }

    fn encode(self) -> Result<Vec<u8>, gif::EncodingError> {
        let mut out = Vec::new();
        let first = &self.patches[0];
        let mut encoder = gif::Encoder::new(&mut out, first.width, first.height, &[])?;
        encoder.set_repeat(gif::Repeat::Infinite)?;
        for mut patch in self.patches {
            let mut frame = gif::Frame::from_rgba_speed(patch.width, patch.height, &mut patch.rgba, 10);
            (frame.left, frame.top, frame.delay, frame.dispose) = (patch.left, patch.top, patch.delay, gif::DisposalMethod::Keep);
            encoder.write_frame(&frame)?;
        }
        drop(encoder);
        Ok(out)
    }
}

/// Puts a GIF on the clipboard as a file, which chat apps paste still animated, and as GIF data for apps that read images.
fn copy_gif(name: &str, gif: &[u8]) -> std::io::Result<()> {
    let dir = std::env::temp_dir().join("chesslib-gif");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(name);
    std::fs::write(&path, gif)?;
    let item = objc2_app_kit::NSPasteboardItem::new();
    item.setData_forType(&NSData::with_bytes(gif), ns_string!("com.compuserve.gif"));
    if let Some(url) = objc2_foundation::NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy())).absoluteString() {
        item.setString_forType(&url, ns_string!("public.file-url"));
    }
    let pasteboard = objc2_app_kit::NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    let items = objc2_foundation::NSArray::from_retained_slice(&[objc2::runtime::ProtocolObject::from_retained(item)]);
    if pasteboard.writeObjects(&items) { Ok(()) } else { Err(std::io::Error::other("the clipboard refused the GIF")) }
}

#[cfg(test)]
#[test]
fn gif_rejects_mismatched_row_widths() {
    let frames = [[4, 3], [6, 3]].map(|size| egui::ColorImage::filled(size, Color32::RED));
    let mut gif = GifFrames::default();
    let [first, second] = frames;
    gif.push(first, 100).unwrap();
    assert!(gif.push(second, 300).is_err());
}

#[cfg(test)]
#[test]
fn gif_frames_after_the_first_hold_only_what_changed() {
    let first = egui::ColorImage::filled([4, 3], Color32::RED);
    let mut second = first.clone();
    second.pixels[4 + 2] = Color32::BLUE;
    let mut frames = GifFrames::default();
    frames.push(first.clone(), 100).unwrap();
    frames.push(second, 100).unwrap();
    frames.push(first, 300).unwrap();
    let gif = frames.encode().unwrap();
    let mut decoder = gif::DecodeOptions::new().read_info(gif.as_slice()).unwrap();
    let mut boxes = Vec::new();
    while let Some(frame) = decoder.read_next_frame().unwrap() {
        boxes.push((frame.left, frame.top, frame.width, frame.height, frame.delay));
    }
    assert_eq!(boxes, [(0, 0, 4, 3, 100), (2, 1, 1, 1, 100), (2, 1, 1, 1, 300)]);
}

/// Pasted text as PGN: a bare FEN (a puzzle, say) becomes a game starting from that position.
pub fn pasted_pgn(text: String) -> String {
    match text.trim().parse::<Fen>() {
        Ok(_) => format!("[SetUp \"1\"]\n[FEN \"{}\"]\n\n*\n", text.trim()),
        Err(_) => text,
    }
}

/// The game id in a lichess game link (lichess.org/AbCd1234 or lichess.org/game/AbCd1234, with an optional player id, /black, #ply or ?query).
fn lichess_id(text: &str) -> Option<String> {
    let text = text.trim();
    let rest = text.strip_prefix("https://").or_else(|| text.strip_prefix("http://")).unwrap_or(text);
    let rest = rest.strip_prefix("www.").unwrap_or(rest).strip_prefix("lichess.org/")?;
    let rest = rest.strip_prefix("game/").unwrap_or(rest);
    let rest = rest.strip_prefix("export/").unwrap_or(rest);
    let segment = rest.split(['/', '#', '?']).next()?;
    // A game id is 8 characters; a player's own link appends 4 more.
    ((segment.len() == 8 || segment.len() == 12) && segment.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| segment[..8].to_owned())
}

#[cfg(test)]
#[test]
fn lichess_links_give_game_ids() {
    assert_eq!(lichess_id(" https://lichess.org/q7ZvsdUF\n").as_deref(), Some("q7ZvsdUF"));
    assert_eq!(lichess_id("lichess.org/q7ZvsdUFab12/black#32").as_deref(), Some("q7ZvsdUF"));
    assert_eq!(lichess_id("https://www.lichess.org/q7ZvsdUF?foo=1").as_deref(), Some("q7ZvsdUF"));
    assert_eq!(lichess_id("https://lichess.org/game/88SoO4WZ/black#105").as_deref(), Some("88SoO4WZ"));
    assert_eq!(lichess_id("https://lichess.org/game/export/88SoO4WZ").as_deref(), Some("88SoO4WZ"));
    assert_eq!(lichess_id("https://lichess.org/study/abcdEFGH"), None);
    assert_eq!(lichess_id("https://lichess.org/q7Zv$dUF"), None);
    assert_eq!(lichess_id("1. e4 e5 *"), None);
}

#[cfg(test)]
#[test]
fn pasted_fen_becomes_a_game() {
    let pgn = pasted_pgn(" 8/8/8/8/8/6k1/8/4K3 b - - 0 42\n".into());
    let game = pgn_reader::Reader::new(pgn.as_bytes()).read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap();
    assert_eq!(game.tag("FEN"), "8/8/8/8/8/6k1/8/4K3 b - - 0 42");
    assert_eq!(pasted_pgn("1. e4 e5 *".into()), "1. e4 e5 *");
}

#[cfg(test)]
#[test]
fn pretty_dates() {
    assert_eq!(pretty_date("2026.11.07").as_deref(), Some("7 Nov 2026"));
    assert_eq!(pretty_date("2026.11.??").as_deref(), Some("Nov 2026"));
    assert_eq!(pretty_date("1858.??.??").as_deref(), Some("1858"));
    assert_eq!(pretty_date("????.??.??"), None);
    assert_eq!(pretty_date(""), None);
}

/// Folders depth-first with their depth, leaving out the insides of collapsed ones.
fn folder_rows<'a>(folders: &'a [library::Folder], collapsed: &HashSet<i64>) -> Vec<(usize, &'a library::Folder)> {
    fn walk<'a>(folders: &'a [library::Folder], parent: Option<i64>, depth: usize, collapsed: &HashSet<i64>, out: &mut Vec<(usize, &'a library::Folder)>) {
        for folder in folders.iter().filter(|f| f.parent == parent) {
            out.push((depth, folder));
            if !collapsed.contains(&folder.id) {
                walk(folders, Some(folder.id), depth + 1, collapsed, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(folders, None, 0, collapsed, &mut out);
    out
}

/// "No folder" and every folder, indented; returns the choice, Some(None) for no folder.
fn folder_picker(ui: &mut egui::Ui, folders: &[library::Folder]) -> Option<Option<i64>> {
    let mut chosen = None;
    if ui.button("No folder").clicked() {
        chosen = Some(None);
    }
    for (depth, folder) in folder_rows(folders, &HashSet::new()) {
        ui.horizontal(|ui| {
            ui.add_space(depth as f32 * 14.0);
            if ui.button(&folder.name).clicked() {
                chosen = Some(Some(folder.id));
            }
        });
    }
    chosen
}

/// A horizontal rule that resizes the area above it when dragged; the height is kept in user defaults under `key`.
fn resize_rule(ui: &mut egui::Ui, height: &mut f32, range: std::ops::RangeInclusive<f32>, key: &NSString) -> bool {
    let (rule, drag) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 5.0), egui::Sense::drag());
    let drag = drag.on_hover_cursor(egui::CursorIcon::ResizeVertical);
    if drag.dragged() {
        // Start from what is shown, so a height above the range's end has no dead zone.
        *height = (height.min(*range.end()) + drag.drag_delta().y).clamp(*range.start(), *range.end());
    }
    if drag.drag_stopped() {
        NSUserDefaults::standardUserDefaults().setDouble_forKey(*height as _, key);
    }
    if drag.hovered() || drag.dragged() {
        ui.painter().hline(rule.x_range(), rule.center().y, egui::Stroke::new(1.0_f32, BEVEL));
    }
    drag.dragged()
}

/// A tag's colour, the same on every run: muted inks that sit on the paper.
fn tag_color(name: &str) -> Color32 {
    const PALETTE: [Color32; 8] = [
        Color32::from_rgb(176, 84, 52),
        Color32::from_rgb(58, 110, 165),
        Color32::from_rgb(61, 125, 82),
        Color32::from_rgb(150, 92, 150),
        Color32::from_rgb(184, 134, 30),
        Color32::from_rgb(40, 128, 128),
        Color32::from_rgb(160, 70, 90),
        Color32::from_rgb(110, 112, 56),
    ];
    // FNV-1a: std's hasher is randomly seeded per run.
    let hash = name.to_lowercase().bytes().fold(0x811c9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x01000193));
    PALETTE[hash as usize % PALETTE.len()]
}

/// A tag pill laid out for painting: colour dot, name, and an optional count or ×.
struct Pill {
    name: Arc<egui::Galley>,
    extra: Option<Arc<egui::Galley>>,
    color: Color32,
}
impl Pill {
    fn new(painter: &egui::Painter, name: &str, extra: Option<&str>, max_width: f32) -> Self {
        Self {
            name: card_text(painter, name, 12.0, INK, max_width, 1),
            extra: extra.map(|text| card_text(painter, text, 11.0, MUTED, 60.0, 1)),
            color: tag_color(name),
        }
    }
    fn size(&self) -> Vec2 {
        Vec2::new(22.0 + self.name.size().x + self.extra.as_ref().map_or(0.0, |e| e.size().x + 6.0) + 9.0, 22.0)
    }
    /// `emphasis`: 0 resting, 1 hovered, 2 selected.
    fn paint(self, painter: &egui::Painter, rect: egui::Rect, emphasis: u8) {
        let fill = self.color.gamma_multiply([0.13, 0.22, 0.34][emphasis as usize]);
        let stroke = if emphasis == 2 { egui::Stroke::new(1.0_f32, self.color) } else { egui::Stroke::new(1.0_f32, self.color.gamma_multiply(0.35)) };
        painter.rect(rect, 11, fill, stroke, egui::StrokeKind::Inside);
        painter.circle_filled(rect.left_center() + Vec2::new(11.0, 0.0), 3.5, self.color);
        let text = rect.left_center() + Vec2::new(20.0, -self.name.size().y / 2.0);
        let width = self.name.size().x;
        painter.galley(text, self.name, INK);
        if let Some(extra) = self.extra {
            painter.galley(egui::pos2(text.x + width + 6.0, rect.center().y - extra.size().y / 2.0), extra, MUTED);
        }
    }
}

/// A clickable tag pill.
fn tag_chip(ui: &mut egui::Ui, name: &str, extra: Option<&str>, selected: bool) -> egui::Response {
    let pill = Pill::new(ui.painter(), name, extra, 180.0);
    let (rect, response) = ui.allocate_exact_size(pill.size(), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, name));
    let emphasis = if selected { 2 } else { u8::from(response.hovered()) };
    pill.paint(ui.painter(), rect, emphasis);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// The tags in `tags` as pills (click one to remove it) and a "+ Tag" menu to type a new tag or pick a known one; true when changed.
fn tag_editor(ui: &mut egui::Ui, tags: &mut std::collections::BTreeSet<String>, known: &[(String, i64)], draft: &mut String, salt: &str) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
        for name in tags.clone() {
            if tag_chip(ui, &name, Some("×"), false).on_hover_text("Remove this tag").clicked() {
                tags.remove(&name);
                changed = true;
            }
        }
        // Pill height: the app-wide button padding would make it taller than the tags beside it.
        ui.spacing_mut().button_padding = Vec2::new(9.0, 2.0);
        let button = egui::Button::new(RichText::new("+ Tag").size(12.0).color(MUTED)).corner_radius(11).min_size(Vec2::new(0.0, 22.0));
        let menu = egui::containers::menu::MenuButton::from_button(button)
            // Clicking into the name field must not close the menu.
            .config(egui::containers::menu::MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside));
        let (button, _) = menu.ui(ui, |ui| {
            ui.set_max_width(240.0);
            let field = ui.add(egui::TextEdit::singleline(draft).id_salt(("tag-draft", salt)).hint_text("New tag, then Return").desired_width(220.0));
            // Read Return before refocusing: lost_focus() reads focus as it is now, and refocusing would hide the loss.
            let submitted = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.memory(|m| m.focused().is_none()) {
                field.request_focus();
            }
            let typed = draft.trim().to_owned();
            if submitted && !typed.is_empty() {
                // Reuse an existing tag's spelling so "endgame" joins "Endgame".
                let name = known.iter().find(|(k, _)| k.to_lowercase() == typed.to_lowercase()).map_or(typed.clone(), |(k, _)| k.clone());
                changed |= tags.insert(name);
                draft.clear();
                ui.close();
            }
            let needle = typed.to_lowercase();
            let offers: Vec<_> = known.iter().filter(|(k, _)| !tags.contains(k) && k.to_lowercase().contains(&needle)).collect();
            if !offers.is_empty() {
                ui.small(if needle.is_empty() { "Your tags" } else { "Matching tags" });
                egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                        for (name, games) in offers {
                            if tag_chip(ui, name, Some(&games.to_string()), false).clicked() {
                                tags.insert(name.clone());
                                changed = true;
                                draft.clear();
                                ui.close();
                            }
                        }
                    });
                });
            }
        });
        if button.clicked() {
            // A fresh menu starts empty, not with a name half-typed into another tag menu.
            draft.clear();
        }
    });
    changed
}

fn saved_width(key: &NSString, default: f32) -> f32 {
    match NSUserDefaults::standardUserDefaults().doubleForKey(key) {
        w if w < 200.0 => default,
        w => w as f32,
    }
}

/// Sets a side panel's width from a drag on egui's edge handle, saving it when the drag ends.
/// The panel itself stays at an exact width: with a width range, egui stores the content's width,
/// so content slightly wider than the panel pushed the edge outward a little every frame.
fn drag_panel_width(ctx: &egui::Context, id: &str, left: bool, width: &mut f32, range: std::ops::RangeInclusive<f32>, key: &NSString) {
    let Some(handle) = ctx.read_response(egui::Id::new(id).with("__resize")) else { return };
    if handle.dragged() && let Some(pointer) = handle.interact_pointer_pos() {
        let screen = ctx.content_rect();
        let wanted = if left { pointer.x - screen.left() } else { screen.right() - pointer.x };
        *width = wanted.clamp(*range.start(), *range.end());
    }
    if handle.drag_stopped() {
        NSUserDefaults::standardUserDefaults().setDouble_forKey(*width as _, key);
    }
}
