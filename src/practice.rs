//! Move practice: a student plays one side of a game's move tree from memory. Each move they must
//! find is a card, keyed by position and move so it carries across games and transpositions, and
//! scheduled by spaced repetition.
use crate::pgn::Replay;
use shakmaty::{CastlingMode, Color, EnPassantMode, Move, Position, fen::Epd, san::SanPlus};
use std::collections::{HashMap, HashSet};

/// Days until a card comes back after 1, 2, 3… right answers in a row.
const DAYS: [i64; 6] = [1, 3, 7, 16, 35, 80];

/// A position (EPD) and the move (UCI) the student should play there.
pub type Key = (String, String);

/// A student's record for one card; the default is a card never tried.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Card {
    pub level: u32,
    /// Unix seconds when the card is next due.
    pub due: i64,
    pub mistakes: u32,
    pub reviews: u32,
}

impl Card {
    /// Records an answer at `now`. A miss brings the card back at once; a right answer to a due card
    /// spaces it further out; a right answer before it is due leaves the schedule alone.
    pub fn answer(&mut self, right: bool, now: i64) {
        if !right {
            (self.level, self.due) = (0, now);
            self.mistakes += 1;
        } else if self.due <= now {
            self.level += 1;
            self.due = now + DAYS[(self.level as usize - 1).min(DAYS.len() - 1)] * 86_400;
        } else {
            return;
        }
        self.reviews += 1;
    }
}

/// The move from `node`'s parent to `node`.
pub fn book_move(book: &Replay, node: usize) -> Option<Move> {
    let before = book.nodes[book.nodes[node].parent?].position.as_ref()?;
    book.nodes[node].san.parse::<SanPlus>().ok()?.san.to_move(before).ok()
}

/// Each book node's card, when the move to it is the student's.
pub fn cards(book: &Replay, student: Color) -> Vec<Option<Key>> {
    (0..book.nodes.len())
        .map(|node| {
            let before = book.nodes[book.nodes[node].parent?].position.as_ref()?;
            let movement = book_move(book, node).filter(|_| before.turn() == student)?;
            Some((Epd::from_position(before, EnPassantMode::Legal).to_string(), movement.to_uci(CastlingMode::Standard).to_string()))
        })
        .collect()
}

/// Every line from the start to a last move, in book order (main line first), as book nodes;
/// lines with no move for the student are left out.
pub fn lines(book: &Replay, cards: &[Option<Key>]) -> Vec<Vec<usize>> {
    let (mut lines, mut stack) = (vec![], vec![vec![0]]);
    while let Some(line) = stack.pop() {
        let last = *line.last().unwrap();
        let next: Vec<usize> = book.nodes[last].children.iter().copied().filter(|&c| book.nodes[c].position.is_some()).collect();
        if next.is_empty() && line.iter().any(|&n| cards[n].is_some()) {
            lines.push(line.clone());
        }
        for &child in next.iter().rev() {
            stack.push([line.as_slice(), &[child]].concat());
        }
    }
    lines
}

/// Unix seconds, the clock cards are scheduled on.
pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn card(record: &HashMap<Key, Card>, key: &Key) -> Card {
    record.get(key).copied().unwrap_or_default()
}

/// Whether any of the student's moves on `line` is due; moves never tried are.
pub fn due(line: &[usize], cards: &[Option<Key>], record: &HashMap<Key, Card>, now: i64) -> bool {
    line.iter().filter_map(|&n| cards[n].as_ref()).any(|key| card(record, key).due <= now)
}

/// The most times the student has missed one of their moves on `line`.
pub fn misses(line: &[usize], cards: &[Option<Key>], record: &HashMap<Key, Card>) -> u32 {
    line.iter().filter_map(|&n| cards[n].as_ref()).map(|key| card(record, key).mistakes).max().unwrap_or(0)
}

/// The line to practise next, out of `todo`. Lines whose due moves were missed before come first
/// (most misses first), then other due moves (longest overdue first), then moves never tried, in
/// book order; with nothing due, the line due soonest. With `most_missed`, the line whose move was
/// missed most comes before all that, due or not. `last` is skipped while another is left.
pub fn pick(lines: &[Vec<usize>], cards: &[Option<Key>], record: &HashMap<Key, Card>, now: i64, todo: &[usize], last: Option<usize>, most_missed: bool) -> usize {
    todo.iter()
        .copied()
        .filter(|&i| Some(i) != last || todo.len() == 1)
        .min_by_key(|&i| {
            let first = if most_missed { -i64::from(misses(&lines[i], cards, record)) } else { 0 };
            let due = lines[i]
                .iter()
                .filter_map(|&n| cards[n].as_ref())
                .map(|key| match card(record, key) {
                    c if c.due > now => (3, 0, c.due),
                    c if c.mistakes > 0 => (0, -i64::from(c.mistakes), c.due),
                    c if c.reviews > 0 => (1, 0, c.due),
                    _ => (2, 0, 0),
                })
                .min();
            (first, due)
        })
        .unwrap_or(0)
}

/// A line out of `todo` picked by `roll` (any number, such as a random one); `last` is skipped while
/// another is left.
pub fn random(todo: &[usize], last: Option<usize>, roll: u64) -> usize {
    let pool: Vec<usize> = todo.iter().copied().filter(|&i| Some(i) != last || todo.len() == 1).collect();
    pool.get(roll as usize % pool.len().max(1)).copied().unwrap_or(0)
}

/// Where on `line` the board goes back to from book node `from`: the point where they part, or
/// earlier when a due move of the line comes before it. A line with nothing left for the student
/// past the parting point (the same line again) goes back to its first due move, or starts over.
pub fn start(book: &Replay, line: &[usize], from: usize, cards: &[Option<Key>], record: &HashMap<Key, Card>, now: i64) -> usize {
    let mut ancestors = HashSet::from([from]);
    let mut node = from;
    while let Some(parent) = book.nodes[node].parent {
        ancestors.insert(parent);
        node = parent;
    }
    let branch = line.iter().rposition(|n| ancestors.contains(n)).unwrap_or(0);
    let last_move = line.iter().rposition(|&n| cards[n].is_some()).unwrap_or(1) - 1;
    let first_due = line.iter().position(|&n| cards[n].as_ref().is_some_and(|k| card(record, k).due <= now));
    if branch > last_move {
        return first_due.map_or(0, |i| i - 1);
    }
    first_due.map_or(branch, |i| branch.min(i - 1))
}

/// Distinct moves to know in the book: (all, never tried, due now, due and missed before).
pub fn tally(cards: &[Option<Key>], record: &HashMap<Key, Card>, now: i64) -> (usize, usize, usize, usize) {
    let unique: HashSet<&Key> = cards.iter().flatten().collect();
    let mut counts = (unique.len(), 0, 0, 0);
    for c in unique.into_iter().map(|k| card(record, k)) {
        counts.1 += usize::from(c.reviews == 0);
        counts.2 += usize::from(c.reviews > 0 && c.due <= now);
        counts.3 += usize::from(c.mistakes > 0 && c.due <= now);
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pgn::Game;

    fn book(pgn: &str) -> Replay {
        let game: Game = pgn_reader::Reader::new(pgn.as_bytes()).read_game(&mut crate::pgn::Parser).unwrap().unwrap().unwrap();
        game.replay().unwrap()
    }

    #[test]
    fn cards_are_spaced_out_and_misses_come_back() {
        let mut card = Card::default();
        card.answer(true, 100);
        assert_eq!((card.level, card.due), (1, 100 + 86_400));
        card.answer(true, 200); // early: no change
        assert_eq!((card.level, card.reviews), (1, 1));
        card.answer(true, card.due);
        assert_eq!(card.level, 2);
        card.answer(false, 500);
        assert_eq!((card.level, card.due, card.mistakes, card.reviews), (0, 500, 1, 3));
    }

    #[test]
    fn lines_follow_the_tree_and_mistakes_come_first() {
        // White's repertoire: 1.e4 e5 2.Nf3, or 1...c5 2.Nf3 d6 3.d4; one side line for White at move 2.
        let book = book("1. e4 e5 (1... c5 2. Nf3 d6 3. d4) 2. Nf3 (2. Bc4) *");
        let cards = cards(&book, Color::White);
        let lines = lines(&book, &cards);
        let sans = |line: &Vec<usize>| line[1..].iter().map(|&n| book.nodes[n].san.as_str()).collect::<Vec<_>>().join(" ");
        assert_eq!(lines.iter().map(sans).collect::<Vec<_>>(), ["e4 e5 Nf3", "e4 e5 Bc4", "e4 c5 Nf3 d6 d4"]);
        assert!(cards[lines[0][2]].is_none(), "Black's moves are not White's cards");

        let mut record = HashMap::new();
        let all = [0, 1, 2];
        assert_eq!(pick(&lines, &cards, &record, 10, &all, None, false), 0, "new lines go in book order");
        // Learn the main line, then miss 2.Nf3 in the Sicilian.
        for &n in &lines[0] {
            if let Some(key) = &cards[n] {
                record.entry(key.clone()).or_insert_with(Card::default).answer(true, 10);
            }
        }
        assert_eq!(pick(&lines, &cards, &record, 10, &all, Some(0), false), 1);
        assert!(!due(&lines[0], &cards, &record, 10) && due(&lines[1], &cards, &record, 10));
        let sicilian_nf3 = cards[lines[2][3]].clone().unwrap();
        record.entry(sicilian_nf3).or_insert_with(Card::default).answer(false, 10);
        assert_eq!(pick(&lines, &cards, &record, 20, &all, Some(1), false), 2, "the missed line comes first");
        assert_eq!(pick(&lines, &cards, &record, 20, &[0, 1], Some(1), false), 0, "only lines left to do");
        assert_eq!(tally(&cards, &record, 20), (5, 2, 1, 1));

        // From the end of the main line, 2.Bc4 parts at 1...e5; the Sicilian goes back to 1...c5 where Nf3 was missed.
        assert_eq!(start(&book, &lines[1], lines[0][3], &cards, &record, 20), 2);
        assert_eq!(start(&book, &lines[2], lines[1][3], &cards, &record, 20), 1);
        // Everything known: the same line again starts over rather than ending at once.
        assert_eq!(start(&book, &lines[0], lines[0][3], &cards, &record, 20), 0);
        // The Sicilian again after its end: back to just before the missed 2.Nf3, not to the start.
        assert_eq!(start(&book, &lines[2], lines[2][5], &cards, &record, 20), 2);

        // Random picks skip the line just played while another is left.
        assert!((0..6).all(|roll| random(&all, Some(1), roll) != 1));
        assert_eq!((0..3).map(|roll| random(&all, None, roll)).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(random(&[1], Some(1), 7), 1, "the only line left goes again");

        // 2.Bc4 missed twice, then learned: not due, yet first when practising the most missed.
        let bc4 = record.entry(cards[lines[1][3]].clone().unwrap()).or_default();
        bc4.answer(false, 20);
        bc4.answer(false, 20);
        bc4.answer(true, 20);
        assert_eq!(lines.iter().map(|l| misses(l, &cards, &record)).collect::<Vec<_>>(), [0, 2, 1]);
        assert_eq!(pick(&lines, &cards, &record, 30, &all, None, false), 2, "the due miss comes first");
        assert_eq!(pick(&lines, &cards, &record, 30, &all, None, true), 1, "the move missed most comes first");
    }
}
