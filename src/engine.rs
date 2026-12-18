use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shakmaty::{Bitboard, Chess, Color, EnPassantMode, Move, Position, Role, fen::Fen, san::SanPlus, uci::UciMove};
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct Evaluation {
    pub score: String,
    pub depth: u32,
    pub line: String,
    pub best: Option<Move>,
    pub white_chance: f64,
    /// 1-based MultiPV rank; 1 is the engine's top line.
    pub multipv: usize,
}

pub enum Event {
    Update(Evaluation),
    Finished(Result<()>),
    Progress { done: usize, total: usize },
    Reviewed(Result<Report>),
    /// The computer's reply in a game against it.
    Moved(Result<Move>),
}

/// How long a search runs: for a time in milliseconds, to a depth, or until stopped.
#[derive(Clone, Copy)]
pub enum Go {
    Time(u64),
    Depth(u32),
    Infinite,
}

pub struct Job {
    pub receive: mpsc::Receiver<Event>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Job {
    // No join: the worker sees the flag within ~50 ms and reaps Stockfish itself.
    // Joining here blocked the UI thread and swallowed the piece-slide animation.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub fn discover() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CHESSLIB_STOCKFISH") {
        return Some(path.into());
    }
    find("stockfish")
}

/// lc0 (Leela Chess Zero), which runs Maia's networks.
pub fn lc0() -> Option<PathBuf> {
    find("lc0")
}

fn find(name: &str) -> Option<PathBuf> {
    ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"]
        .into_iter()
        .map(|dir| PathBuf::from(dir).join(name))
        .find(|p| p.is_file())
        .or_else(|| {
            std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|p| p.join(name))
                    .find(|p| p.is_file())
            })
        })
}

/// Maia's network for a rating from 1100 to 1900 in steps of 100, written once to a temporary file for lc0 to load.
fn maia_weights(rating: u16) -> Result<PathBuf> {
    let bytes: &[u8] = match rating {
        1100 => include_bytes!("../assets/maia/maia-1100.pb.gz"),
        1200 => include_bytes!("../assets/maia/maia-1200.pb.gz"),
        1300 => include_bytes!("../assets/maia/maia-1300.pb.gz"),
        1400 => include_bytes!("../assets/maia/maia-1400.pb.gz"),
        1500 => include_bytes!("../assets/maia/maia-1500.pb.gz"),
        1600 => include_bytes!("../assets/maia/maia-1600.pb.gz"),
        1700 => include_bytes!("../assets/maia/maia-1700.pb.gz"),
        1800 => include_bytes!("../assets/maia/maia-1800.pb.gz"),
        1900 => include_bytes!("../assets/maia/maia-1900.pb.gz"),
        _ => bail!("There is no Maia for rating {rating}"),
    };
    let path = std::env::temp_dir().join(format!("chesslib-maia-{rating}.pb.gz"));
    if std::fs::metadata(&path).map(|m| m.len()).ok() != Some(bytes.len() as u64) {
        // Renamed into place so a half-written file is never loaded.
        let partial = path.with_extension("partial");
        std::fs::write(&partial, bytes)?;
        std::fs::rename(&partial, &path)?;
    }
    Ok(path)
}

pub fn start(
    path: PathBuf,
    position: Chess,
    go: Go,
    lines: usize,
    ctx: eframe::egui::Context,
) -> Job {
    spawn(ctx, move |cancel, emit| {
        let result = (|| {
            let mut engine = Engine::new(path, cancel)?;
            writeln!(engine.input, "setoption name MultiPV value {lines}")?;
            engine.analyze(
                &position,
                &position_command(&position, &[]),
                go,
                cancel,
                |e| emit(Event::Update(e)),
            )?;
            Ok(())
        })();
        emit(Event::Finished(result));
    })
}

/// Stockfish picks a reply, weakened by UCI `Skill Level` (0–20).
/// With `maia`, `path` is lc0 and it plays the move Maia expects from a player of that rating.
pub fn start_move(path: PathBuf, position: Chess, level: u8, maia: Option<u16>, ctx: eframe::egui::Context) -> Job {
    spawn(ctx, move |cancel, emit| {
        let result = (|| {
            let mut engine = Engine::new(path, cancel)?;
            if let Some(rating) = maia {
                // One node is Maia's network alone: searching makes it stronger and less human.
                let weights = maia_weights(rating)?;
                writeln!(engine.input, "setoption name WeightsFile value {}", weights.display())?;
                writeln!(engine.input, "{}\ngo nodes 1", position_command(&position, &[]))?;
                engine.input.flush()?;
                // Long enough for lc0 to compile its Metal shaders on the first run.
                let deadline = Some(Instant::now() + Duration::from_secs(30));
                loop {
                    if let Some(rest) = read_line(&engine.receive, deadline, cancel)?.strip_prefix("bestmove ") {
                        return best_move(rest, &position).context("Maia found no move");
                    }
                }
            }
            writeln!(engine.input, "setoption name Skill Level value {}", level.min(20))?;
            // shortcut: sends only the FEN, so Stockfish cannot see repetitions; send the move list if draws by repetition matter.
            let evaluation = engine.analyze(&position, &position_command(&position, &[]), Go::Time(800), cancel, |_| {})?;
            evaluation.best.context("Stockfish found no move")
        })();
        emit(Event::Moved(result));
    })
}

pub fn start_review(
    path: PathBuf,
    positions: Vec<(usize, Chess)>,
    ctx: eframe::egui::Context,
) -> Job {
    spawn(ctx, move |cancel, emit| {
        let result = review(path, &positions, cancel, |done, total| {
            emit(Event::Progress { done, total })
        });
        emit(Event::Reviewed(result));
    })
}

fn spawn(
    ctx: eframe::egui::Context,
    work: impl FnOnce(&AtomicBool, &dyn Fn(Event)) + Send + 'static,
) -> Job {
    let (send, receive) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::spawn(move || {
        work(&flag, &|event| {
            let _ = send.send(event);
            ctx.request_repaint();
        })
    });
    Job {
        receive,
        cancel,
    }
}

// Always reap the engine, including cancellation, protocol errors and broken pipes.
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Engine {
    _process: Process,
    input: ChildStdin,
    receive: mpsc::Receiver<std::io::Result<String>>,
}

impl Engine {
    fn new(path: PathBuf, cancel: &AtomicBool) -> Result<Self> {
        let mut child = Process(
            Command::new(&path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| format!("Could not start {}", path.display()))?,
        );
        let input = child.0.stdin.take().context("No engine input")?;
        let output = child.0.stdout.take().context("No engine output")?;
        let (send, receive) = mpsc::sync_channel(64);
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut engine = Self {
            _process: child,
            input,
            receive,
        };
        writeln!(engine.input, "uci")?;
        engine.input.flush()?;
        wait_for(&engine.receive, "uciok", cancel)?;
        writeln!(
            engine.input,
            "setoption name Threads value 1\nsetoption name Hash value 64\nisready"
        )?;
        engine.input.flush()?;
        wait_for(&engine.receive, "readyok", cancel)?;
        Ok(engine)
    }

    fn analyze(
        &mut self,
        position: &Chess,
        command: &str,
        go: Go,
        cancel: &AtomicBool,
        mut update: impl FnMut(Evaluation),
    ) -> Result<Evaluation> {
        if let Some(outcome) = position.outcome().known() {
            let white_chance = match outcome.winner() {
                Some(Color::White) => 100.0,
                Some(Color::Black) => 0.0,
                None => 50.0,
            };
            return Ok(Evaluation {
                score: if outcome.winner().is_none() {
                    "0.00".into()
                } else {
                    "Checkmate".into()
                },
                depth: 0,
                line: String::new(),
                best: None,
                white_chance,
                multipv: 1,
            });
        }
        writeln!(self.input, "{command}")?;
        match go {
            Go::Time(ms) => writeln!(self.input, "go movetime {ms}")?,
            Go::Depth(depth) => writeln!(self.input, "go depth {depth}")?,
            Go::Infinite => writeln!(self.input, "go infinite")?,
        }
        self.input.flush()?;
        let deadline = match go {
            Go::Time(ms) => Some(Instant::now() + Duration::from_millis(ms) + Duration::from_secs(10)),
            Go::Depth(_) | Go::Infinite => None,
        };
        let mut latest = None;
        loop {
            let line = read_line(&self.receive, deadline, cancel)?;
            if let Some(evaluation) = parse_info(&line, position) {
                update(evaluation.clone());
                if evaluation.multipv == 1 {
                    latest = Some(evaluation);
                }
            }
            if let Some(rest) = line.strip_prefix("bestmove ") {
                let mut latest = latest.context("Stockfish returned no usable evaluation")?;
                // With a Skill Level set, bestmove can differ from the top line's first move.
                if let Some(movement) = best_move(rest, position) {
                    latest.best = Some(movement);
                }
                return Ok(latest);
            }
        }
    }
}

/// The move in what follows "bestmove ".
fn best_move(rest: &str, position: &Chess) -> Option<Move> {
    rest.split_whitespace().next().and_then(|uci| uci.parse::<UciMove>().ok()?.to_move(position).ok())
}

fn position_command(initial: &Chess, moves: &[Move]) -> String {
    let mut command = format!(
        "position fen {}",
        Fen::from_position(initial, EnPassantMode::Legal)
    );
    if !moves.is_empty() {
        command.push_str(" moves");
        for &movement in moves {
            command.push(' ');
            command.push_str(&UciMove::from_standard(movement).to_string());
        }
    }
    command
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    Brilliant,
    Best,
    Good,
    Inaccuracy,
    Mistake,
    Blunder,
}
impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Self::Brilliant => "Brilliant",
            Self::Best => "Best",
            Self::Good => "Good",
            Self::Inaccuracy => "Inaccuracy",
            Self::Mistake => "Mistake",
            Self::Blunder => "Blunder",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewedMove {
    pub node: usize,
    pub white: bool,
    pub quality: Quality,
    pub accuracy: f64,
    pub loss: f64,
    pub score: String,
    pub best: String,
    pub depth: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub moves: Vec<ReviewedMove>,
    pub milliseconds_per_position: u64,
}
impl Report {
    pub fn accuracy(&self, white: bool) -> Option<f64> {
        let moves: Vec<_> = self.moves.iter().filter(|m| m.white == white).collect();
        (!moves.is_empty())
            .then(|| moves.iter().map(|m| m.accuracy).sum::<f64>() / moves.len() as f64)
    }
    pub fn count(&self, white: bool, quality: Quality) -> usize {
        self.moves
            .iter()
            .filter(|m| m.white == white && m.quality == quality)
            .count()
    }
}

/// Winning chances, in percentage points, a move must lose to count as a mistake.
pub const MISTAKE: f64 = 10.0;

fn classify(
    before: &Evaluation,
    after: &Evaluation,
    white: bool,
    best: bool,
    sacrificed: i32,
) -> (Quality, f64, f64) {
    let mover = |e: &Evaluation| if white { e.white_chance } else { 100.0 - e.white_chance };
    let loss =
        ((before.white_chance - after.white_chance) * if white { 1.0 } else { -1.0 }).max(0.0);
    // Lichess's published move formula; our game score is a simple mean, not their game metric.
    let accuracy = if loss == 0.0 {
        100.0
    } else {
        (103.1668 * (-0.04354 * loss).exp() - 3.1669).clamp(0.0, 100.0)
    };
    let quality = if loss >= 20.0 {
        Quality::Blunder
    } else if loss >= MISTAKE {
        Quality::Mistake
    } else if loss >= 5.0 {
        Quality::Inaccuracy
    // Chess.com's idea: a piece (not a pawn) given up for the best move, while not already winning nor left losing.
    } else if sacrificed >= 2 && (best || loss < 1.0) && mover(before) < 90.0 && mover(after) >= 40.0 {
        Quality::Brilliant
    } else if best {
        Quality::Best
    } else {
        Quality::Good
    };
    (quality, accuracy, loss)
}

fn value(role: Role) -> i32 {
    match role {
        Role::Pawn => 1,
        Role::Knight | Role::Bishop => 3,
        Role::Rook => 5,
        Role::Queen => 9,
        Role::King => 0,
    }
}

/// Material on the board in pawn units, positive when `side` has the advantage.
pub(crate) fn material_balance(position: &Chess, side: Color) -> i32 {
    position
        .board()
        .iter()
        .map(|(_, piece)| value(piece.role) * if piece.color == side { 1 } else { -1 })
        .sum()
}

/// What the side to move could win with one capture on each of `squares`, summed: the victim's value, less the
/// capturer's when the square is defended. A one-move look, not a full exchange.
fn hanging(position: &Chess, squares: Bitboard) -> i32 {
    let board = position.board();
    let mut gain = [0; 64];
    for m in position.legal_moves() {
        let (Some(victim), Some(from)) = (m.capture(), m.from()) else { continue };
        if !squares.contains(m.to()) {
            continue;
        }
        let defended = board.attacks_to(m.to(), !position.turn(), board.occupied().without(from)).any();
        let take = value(victim) - if defended { value(m.role()) } else { 0 };
        gain[m.to() as usize] = gain[m.to() as usize].max(take);
    }
    gain.iter().sum()
}

/// Material the move from `before` to `after` offers with the piece it moved: what taking it would win, less what it
/// already stood to lose where it was and what the move won. Zero for a reply to check, which is forced, not offered.
fn sacrifice(before: &Chess, after: &Chess) -> i32 {
    let Ok(threats) = before.clone().swap_turn() else { return 0 };
    let us = before.turn();
    let (was, is) = (before.board().by_color(us), after.board().by_color(us));
    hanging(after, is & !was) - hanging(&threats, was & !is)
        - (material_balance(after, us) - material_balance(before, us))
}

/// White's winning chances in percent for an evaluation in centipawns from White's side.
fn win_chance(centipawns: f64) -> f64 {
    100.0 / (1.0 + (-0.00368208 * centipawns).exp())
}

/// An evaluation as a PGN comment carries it, Lichess's `[%eval 0.18]` or `[%eval #-3]`: White's side, maybe `,depth` after.
pub fn pgn_eval(value: &str) -> Option<Evaluation> {
    let (value, depth) = value.split_once(',').unwrap_or((value, "0"));
    let (score, white_chance) = match value.strip_prefix('#') {
        Some(mate) => {
            let mate: i32 = mate.parse().ok()?;
            (format!("Mate {mate:+}"), if mate > 0 { 100.0 } else { 0.0 })
        }
        None => {
            let pawns: f64 = value.parse().ok()?;
            (format!("{pawns:+.2}"), win_chance(pawns * 100.0))
        }
    };
    Some(Evaluation { score, depth: depth.parse().unwrap_or(0), line: String::new(), best: None, white_chance, multipv: 1 })
}

/// A review from the evaluations a PGN carries after each move of `positions` (the main line), as Lichess exports them;
/// None unless every move has one, a final mate aside. They name no best move, so no move rates Best.
pub fn pgn_report(positions: &[(usize, Chess)], eval: impl Fn(usize) -> Option<Evaluation>) -> Option<Report> {
    // Lichess rates the standard start +0.2; another start counts from the first move's evaluation.
    let mut before = (positions.first()?.1 == Chess::default()).then(|| pgn_eval("0.2")).flatten();
    let mut report = Report { moves: vec![], milliseconds_per_position: 0 };
    for (i, pair) in positions.windows(2).enumerate() {
        let (node, position) = &pair[1];
        // Lichess leaves the mating move unevaluated.
        let mate = || {
            let white_won = position.turn() == Color::Black;
            (i + 2 == positions.len() && position.is_checkmate()).then(|| Evaluation {
                score: "Checkmate".into(),
                white_chance: if white_won { 100.0 } else { 0.0 },
                ..pgn_eval("0").unwrap()
            })
        };
        let after = eval(*node).or_else(mate)?;
        let white = pair[0].1.turn() == Color::White;
        let (quality, accuracy, loss) = classify(before.as_ref().unwrap_or(&after), &after, white, false, sacrifice(&pair[0].1, position));
        report.moves.push(ReviewedMove { node: *node, white, quality, accuracy, loss, score: after.score.clone(), best: String::new(), depth: after.depth });
        before = Some(after);
    }
    (!report.moves.is_empty()).then_some(report)
}

fn review(
    path: PathBuf,
    positions: &[(usize, Chess)],
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize, usize),
) -> Result<Report> {
    anyhow::ensure!(positions.len() >= 2, "The game has no moves to analyze");
    let mut engine = Engine::new(path, cancel)?;
    let mut report = Report {
        moves: vec![],
        milliseconds_per_position: 500,
    };
    let initial = &positions[0].1;
    let mut played = vec![];
    let mut before = engine.analyze(
        initial,
        &position_command(initial, &played),
        Go::Time(500),
        cancel,
        |_| {},
    )?;
    progress(1, positions.len());
    for pair in positions.windows(2) {
        if cancel.load(Ordering::Relaxed) {
            bail!("Game analysis stopped");
        }
        let previous = &pair[0].1;
        let (node, position) = &pair[1];
        let movement = previous
            .legal_moves()
            .into_iter()
            .find(|&movement| {
                let mut next = previous.clone();
                next.play_unchecked(movement);
                next == *position
            })
            .context("Game contains an invalid continuation")?;
        played.push(movement);
        let after = engine.analyze(
            position,
            &position_command(initial, &played),
            Go::Time(500),
            cancel,
            |_| {},
        )?;
        let white = previous.turn() == Color::White;
        let (quality, accuracy, loss) = classify(&before, &after, white, before.best == Some(movement), sacrifice(previous, position));
        report.moves.push(ReviewedMove {
            node: *node,
            white,
            quality,
            accuracy,
            loss,
            score: after.score.clone(),
            best: before.line.clone(),
            depth: after.depth,
        });
        progress(played.len() + 1, positions.len());
        before = after;
    }
    Ok(report)
}

fn read_line(
    receive: &mpsc::Receiver<std::io::Result<String>>,
    deadline: Option<Instant>,
    cancel: &AtomicBool,
) -> Result<String> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("Analysis stopped");
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            bail!("Stockfish did not respond in time. Try analyzing again.");
        }
        match receive.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => return Ok(line?),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("Stockfish exited unexpectedly"),
        }
    }
}

fn wait_for(
    receive: &mpsc::Receiver<std::io::Result<String>>,
    expected: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while read_line(receive, Some(deadline), cancel)?.trim() != expected {}
    Ok(())
}

fn parse_info(line: &str, position: &Chess) -> Option<Evaluation> {
    let words: Vec<_> = line.split_whitespace().collect();
    if words.first() != Some(&"info")
        || words.contains(&"lowerbound")
        || words.contains(&"upperbound")
    {
        return None;
    }
    let at = |key| words.iter().position(|&word| word == key);
    let score_at = at("score")?;
    let value: i32 = words.get(score_at + 2)?.parse().ok()?;
    let white_value = if position.turn() == Color::White {
        value
    } else {
        value.checked_neg()?
    };
    let kind = *words.get(score_at + 1)?;
    let score = match kind {
        "cp" => format!("{:+.2}", f64::from(white_value) / 100.0),
        "mate" => format!("Mate {white_value:+}"),
        _ => return None,
    };
    let depth = words.get(at("depth")? + 1)?.parse().ok()?;
    let mut pos = position.clone();
    let mut moves = Vec::new();
    let mut best = None;
    for word in words.get(at("pv")? + 1..)? {
        let movement = word.parse::<UciMove>().ok()?.to_move(&pos).ok()?;
        if best.is_none() {
            best = Some(movement);
        }
        moves.push(SanPlus::from_move(pos.clone(), movement).to_string());
        pos.play_unchecked(movement);
    }
    Some(Evaluation {
        multipv: match at("multipv") {
            Some(i) => words.get(i + 1)?.parse().ok()?,
            None => 1,
        },
        score,
        depth,
        line: moves.join(" "),
        best,
        white_chance: if kind == "cp" {
            win_chance(f64::from(white_value))
        } else if white_value > 0 || (value == 0 && position.turn() == Color::Black) {
            100.0
        } else {
            0.0
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn analyze(
        path: PathBuf,
        position: Chess,
        cancel: &AtomicBool,
        update: impl FnMut(Evaluation),
    ) -> Result<()> {
        Engine::new(path, cancel)?.analyze(
            &position,
            &position_command(&position, &[]),
            Go::Time(3000),
            cancel,
            update,
        )?;
        Ok(())
    }
    #[test]
    fn scores_are_white_relative_and_pv_is_legal_san() {
        let pos = Chess::default();
        let e = parse_info("info depth 12 score cp 34 pv e2e4 e7e5 g1f3", &pos).unwrap();
        assert_eq!(e.score, "+0.34");
        assert_eq!(e.line, "e4 e5 Nf3");
        let mut black = pos.clone();
        black.play_unchecked(e.best.unwrap());
        assert_eq!(
            parse_info("info depth 10 score cp 25 pv e7e5", &black)
                .unwrap()
                .score,
            "-0.25"
        );
        assert_eq!(
            parse_info("info depth 10 score mate -3 pv e7e5", &black)
                .unwrap()
                .score,
            "Mate +3"
        );
        assert!(parse_info("info depth 1 score cp 0 pv e2e5", &pos).is_none());
        assert!(parse_info("info depth 1 score cp 0 lowerbound pv e2e4", &pos).is_none());
        assert_eq!(e.multipv, 1);
        let second = parse_info("info depth 12 multipv 2 score cp 20 pv d2d4", &pos).unwrap();
        assert_eq!((second.multipv, second.line.as_str()), (2, "d4"));
    }
    #[test]
    fn engine_failure_timeout_and_cancellation_are_reported() {
        assert!(
            analyze(
                PathBuf::from("/nonexistent/chesslib-stockfish"),
                Chess::default(),
                &AtomicBool::new(false),
                |_| {}
            )
            .is_err()
        );
        let (send, receive) = mpsc::channel();
        let now = Instant::now();
        assert!(
            read_line(&receive, Some(now), &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("time")
        );
        assert!(
            read_line(
                &receive,
                Some(now + Duration::from_secs(5)),
                &AtomicBool::new(true)
            )
            .unwrap_err()
            .to_string()
            .contains("stopped")
        );
        drop(send);
        assert!(
            read_line(
                &receive,
                Some(now + Duration::from_secs(5)),
                &AtomicBool::new(false)
            )
            .unwrap_err()
            .to_string()
            .contains("exited")
        );
        let mut black = Chess::default();
        black.play_unchecked("e2e4".parse::<UciMove>().unwrap().to_move(&black).unwrap());
        assert!(parse_info("info depth 1 score cp -2147483648 pv e7e5", &black).is_none());
    }

    #[test]
    fn review_metrics_respect_side_thresholds_and_empty_sides() {
        let pos = Chess::default();
        let movement = "e2e4".parse::<UciMove>().unwrap().to_move(&pos).unwrap();
        let before = Evaluation {
            score: "0.00".into(),
            depth: 12,
            line: "e4".into(),
            best: Some(movement),
            white_chance: 50.0,
            multipv: 1,
        };
        for (loss, quality) in [
            (0.0, Quality::Best),
            (4.9, Quality::Best),
            (5.0, Quality::Inaccuracy),
            (10.0, Quality::Mistake),
            (20.0, Quality::Blunder),
        ] {
            let mut after = before.clone();
            after.white_chance -= loss;
            let (got, accuracy, actual_loss) = classify(&before, &after, true, true, 0);
            assert_eq!(got, quality);
            assert!((actual_loss - loss).abs() < 1e-9);
            assert!((0.0..=100.0).contains(&accuracy));
        }
        let mut after = before.clone();
        after.white_chance = 75.0;
        assert_eq!(
            classify(&before, &after, false, true, 0).0,
            Quality::Blunder
        );
        assert_eq!(classify(&before, &after, true, true, 0).1, 100.0);
        assert_eq!(classify(&before, &before, true, false, 0).0, Quality::Good);
        assert_eq!(classify(&before, &before, true, true, 2).0, Quality::Brilliant);
        assert_eq!(classify(&before, &before, true, true, 1).0, Quality::Best, "a pawn is no brilliancy");
        let mut won = before.clone();
        won.white_chance = 95.0;
        assert_eq!(classify(&won, &won, true, true, 3).0, Quality::Best, "already winning");
        let report = Report {
            moves: vec![ReviewedMove {
                node: 1,
                white: false,
                quality: Quality::Blunder,
                accuracy: 20.0,
                loss: 30.0,
                score: "-2".into(),
                best: String::new(),
                depth: 12,
            }],
            milliseconds_per_position: 500,
        };
        assert_eq!(report.accuracy(true), None);
        assert_eq!(report.accuracy(false), Some(20.0));
        assert_eq!(report.count(false, Quality::Blunder), 1);
        let restored: Report =
            serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap();
        assert_eq!(restored.accuracy(false), Some(20.0));
    }

    #[test]
    fn sacrifice_counts_material_newly_offered() {
        let given = |fen: &str, uci: &str| {
            let before: Chess = fen.parse::<Fen>().unwrap().into_position(shakmaty::CastlingMode::Standard).unwrap();
            let mut after = before.clone();
            after.play_unchecked(uci.parse::<UciMove>().unwrap().to_move(&before).unwrap());
            sacrifice(&before, &after)
        };
        // Bxh7+: a bishop for a pawn.
        assert_eq!(given("r1bq1rk1/pppn1ppp/4p3/3pP3/3P4/3B1N2/PPP2PPP/RNBQK2R w KQ - 0 1", "d3h7"), 2);
        // Bxc6 trades a bishop for a knight.
        assert!(given("r1bqkbnr/1ppp1ppp/p1n5/1B2p3/4P3/5N2/PPPP1PPP/RNBQK2R w KQkq - 0 4", "b5c6") < 2);
        // Saving the queen from a fork leaves the rook, which was lost anyway.
        assert!(given("4k3/8/8/8/8/2n5/8/1R1Q2K1 w - - 0 1", "d1f3") < 2);
        // Rg7+: the rook for the knight, though the check also stops Rxh6.
        assert_eq!(given("8/4k2p/1p2nr1P/p3N3/4p3/4K3/PPP5/6R1 w - - 4 50", "g1g7"), 2);
        // An attacked knight moving to another attacked square was lost anyway.
        assert_eq!(given("4k3/8/3p4/1p6/N7/8/8/4K3 w - - 0 1", "a4c5"), 0);
        // The Queen's Gambit offers only a pawn.
        assert_eq!(given("rnbqkbnr/ppp1pppp/8/3p4/3P4/8/PPP1PPPP/RNBQKBNR w KQkq - 0 2", "c2c4"), 1);
    }

    #[test]
    #[ignore = "requires an installed lc0 executable"]
    fn installed_lc0_plays_maia() {
        let mut moves = vec![];
        for (fen, rating) in [
            ("rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq c6 0 2", 1500),
            ("r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3", 1100),
        ] {
            let position: Chess = fen.parse::<Fen>().unwrap().into_position(shakmaty::CastlingMode::Standard).unwrap();
            let job = start_move(lc0().expect("lc0 not found"), position, 0, Some(rating), eframe::egui::Context::default());
            match job.receive.recv_timeout(Duration::from_secs(40)).unwrap() {
                Event::Moved(movement) => moves.push(movement.unwrap().to_uci(shakmaty::CastlingMode::Standard).to_string()),
                _ => panic!("expected a move"),
            }
        }
        // What lc0 played with these nets from the command line.
        assert_eq!(moves, ["g1f3", "f1c4"]);
        assert!(maia_weights(1000).is_err());
    }

    #[test]
    #[ignore = "requires an installed Stockfish executable"]
    fn installed_stockfish_continuous_and_whole_game_review() {
        let path = discover().unwrap();
        let cancel = AtomicBool::new(false);
        let mut engine = Engine::new(path.clone(), &cancel).unwrap();
        let position = Chess::default();
        let now = Instant::now();
        let result = engine.analyze(
            &position,
            &position_command(&position, &[]),
            Go::Infinite,
            &cancel,
            |_| {
                if now.elapsed() > Duration::from_millis(3200) {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(result.is_err());
        assert!(now.elapsed() >= Duration::from_millis(3200));
        // A max depth ends the search on its own, at that depth.
        let cancel = AtomicBool::new(false);
        let deep = Engine::new(path.clone(), &cancel).unwrap().analyze(&position, &position_command(&position, &[]), Go::Depth(8), &cancel, |_| {}).unwrap();
        assert_eq!(deep.depth, 8);
        let game =pgn_reader::Reader::new("1. f3 e5 2. g4 Qh4# 0-1".as_bytes())
            .read_game(&mut crate::pgn::Parser)
            .unwrap()
            .unwrap()
            .unwrap();
        let positions = game.mainline_positions().unwrap();
        let mut progress = vec![];
        let report = review(path, &positions, &AtomicBool::new(false), |done, total| {
            progress.push((done, total))
        })
        .unwrap();
        assert_eq!(report.moves.len(), 4);
        assert_eq!(progress.last(), Some(&(5, 5)));
        assert!(
            report
                .moves
                .iter()
                .any(|m| m.white && m.quality == Quality::Blunder)
        );
        assert_eq!(report.moves[3].score, "Checkmate");
        assert!(report.accuracy(true).unwrap() < report.accuracy(false).unwrap());
    }

    #[test]
    #[ignore = "requires an installed Stockfish executable"]
    fn installed_stockfish_analyzes_and_cancels() {
        let path = discover().expect("Stockfish not found");
        let mut updates = vec![];
        analyze(
            path.clone(),
            Chess::default(),
            &AtomicBool::new(false),
            |e| updates.push(e),
        )
        .unwrap();
        assert!(updates.iter().any(|e| e.depth > 0 && e.best.is_some()));
        let mut weak = Engine::new(path.clone(), &AtomicBool::new(false)).unwrap();
        writeln!(weak.input, "setoption name Skill Level value 0").unwrap();
        let position = Chess::default();
        let reply = weak
            .analyze(&position, &position_command(&position, &[]), Go::Time(300), &AtomicBool::new(false), |_| {})
            .unwrap();
        assert!(position.is_legal(reply.best.unwrap()));
        let cancel = AtomicBool::new(false);
        let now = Instant::now();
        assert!(
            analyze(path, Chess::default(), &cancel, |_| {
                cancel.store(true, Ordering::Relaxed);
            })
            .is_err()
        );
        assert!(now.elapsed() < Duration::from_secs(2));
    }
}
