//! The progress block a long run redraws on stderr.

use super::*;

/// The files in hand now, the ones already done scrolling away above them, and
/// a line under them saying how far along the run is.
///
/// The block at the bottom is redrawn in place, so what is on the screen is
/// everything that has happened, then what is happening, then how much is left.
///
/// It goes to stderr because stdout is the report, which is read by
/// `scripts/corpus-check` among others, and it stays off unless stderr is a
/// terminal: a redrawn block in a log file is noise with escape codes in it.
pub(super) struct Progress {
    pub(super) total: usize,
    pub(super) done: AtomicUsize,
    pub(super) violated: AtomicUsize,
    pub(super) started: std::time::Instant,
    /// Asked of the terminal once. The block is repainted from every worker,
    /// and a run over a tree is not the place to ask four thousand times.
    pub(super) width: usize,
    /// How many files in hand to name before the rest become a count. Half the
    /// screen at most: the block says what is happening, it is not the thing
    /// that happens.
    pub(super) room: usize,
    pub(super) live: std::sync::Mutex<Live>,
    pub(super) on: bool,
}

/// What the bottom of the screen is showing.
pub(super) struct Live {
    /// One slot per worker, holding the file it has in hand. A worker that
    /// finishes leaves its slot for the next file to take.
    pub(super) running: Vec<Option<String>>,
    /// Lines the last paint left on the screen, so the next one knows how far
    /// up to go to take them back.
    pub(super) painted: usize,
}

/// The last `room` columns of a path.
///
/// From the right, because the end of a path is the part that says which file
/// it is: forty files under `local/lib/perl5/` share every column on the left.
pub(super) fn path_tail(path: &str, room: usize) -> String {
    use unicode_width::UnicodeWidthStr;

    if path.width() <= room {
        return path.to_string();
    }
    let tail = fitting(path.chars().rev(), room);
    format!("…{}", tail.chars().rev().collect::<String>())
}

/// The first `room` columns of a line, for the lines that are read from the
/// left — which is every line here that is not a bare path.
pub(super) fn head_within(line: &str, room: usize) -> String {
    use unicode_width::UnicodeWidthStr;

    if line.width() <= room {
        return line.to_string();
    }
    format!("{}…", fitting(line.chars(), room))
}

/// As many of `chars` as fit in `room` columns, with one column kept back for
/// the ellipsis standing in for what was cut.
pub(super) fn fitting(chars: impl Iterator<Item = char>, room: usize) -> String {
    use unicode_width::UnicodeWidthChar;

    let mut kept = String::new();
    let mut used = 1;
    for ch in chars {
        let w = ch.width().unwrap_or(0);
        if used + w > room {
            break;
        }
        used += w;
        kept.push(ch);
    }
    kept
}

impl Progress {
    /// The size assumed for a terminal that will not say what its size is.
    const FALLBACK_SIZE: (usize, usize) = (72, 24);
    /// The narrowest the block is drawn, however narrow the terminal says it is:
    /// below this a path is all ellipsis.
    const NARROWEST: usize = 24;

    pub(super) fn new(total: usize, workers: usize) -> Self {
        use std::io::IsTerminal;

        let (width, height) = terminal_size::terminal_size_of(io::stderr()).map_or(
            Self::FALLBACK_SIZE,
            |(terminal_size::Width(width), terminal_size::Height(height))| {
                (usize::from(width), usize::from(height))
            },
        );
        Progress {
            total,
            done: AtomicUsize::new(0),
            violated: AtomicUsize::new(0),
            started: std::time::Instant::now(),
            width: width.max(Self::NARROWEST),
            room: (height / 2).max(1),
            live: std::sync::Mutex::new(Live {
                running: vec![None; workers],
                painted: 0,
            }),
            on: total > 1 && io::stderr().is_terminal(),
        }
    }

    /// A worker has this file in hand. What comes back is the slot to give to
    /// [`Progress::finished`] when it is done with it.
    pub(super) fn taken(&self, path: &std::path::Path) -> usize {
        if !self.on {
            return 0;
        }
        let mut live = self.lock();
        // There is always a free slot: a worker asks for one only after giving
        // its last one back, and there are as many slots as there are workers.
        let slot = live.running.iter().position(Option::is_none).unwrap_or(0);
        live.running[slot] = Some(path.display().to_string());
        self.paint(&mut live, &[]);
        slot
    }

    /// That file is done. `said` scrolls away above the block: what the run has
    /// to say about the file, and under it whatever evidence was asked for.
    pub(super) fn finished(&self, slot: usize, violated: bool, said: &[String]) {
        if !self.on {
            return;
        }
        self.done.fetch_add(1, Ordering::Relaxed);
        if violated {
            self.violated.fetch_add(1, Ordering::Relaxed);
        }
        let mut live = self.lock();
        live.running[slot] = None;
        self.paint(&mut live, said);
    }

    /// One finished file as the line that scrolls away: the path from the end
    /// that names it, and what came of it.
    pub(super) fn verdict(&self, path: &std::path::Path, result: &str) -> String {
        let room = self.width.saturating_sub(result.len() + 6);
        format!(
            "{} ... {result}",
            path_tail(&path.display().to_string(), room)
        )
    }

    /// Take the block back before anything is printed on top of it.
    pub(super) fn clear(&self) {
        if !self.on {
            return;
        }
        let mut live = self.lock();
        if live.painted == 0 {
            return;
        }
        let mut out = String::new();
        Self::to_top(&mut out, live.painted);
        out.push_str("\x1b[J");
        live.painted = 0;
        Self::write(&out);
    }

    /// A worker panicking mid-paint leaves a poisoned lock and a half-drawn
    /// block; neither is a reason to bring the run down.
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, Live> {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Back to the first line of the block, from wherever in it the cursor was
    /// left.
    pub(super) fn to_top(out: &mut String, painted: usize) {
        use std::fmt::Write as _;

        out.push('\r');
        if painted > 1 {
            let _ = write!(out, "\x1b[{}A", painted - 1);
        }
    }

    /// Redraw the block, having scrolled `said` away above it first.
    ///
    /// One string and one write: the cursor arithmetic only holds if nothing
    /// else writes between the moves, and two workers painting a line each
    /// would interleave them.
    pub(super) fn paint(&self, live: &mut Live, said: &[String]) {
        use std::fmt::Write as _;

        let mut out = String::new();
        Self::to_top(&mut out, live.painted);

        let room = self.width.saturating_sub(1);
        for line in said {
            let _ = writeln!(out, "\x1b[2K{}", head_within(line, room));
        }

        let mut painted = 0;
        let running: Vec<&String> = live.running.iter().flatten().collect();
        for name in running.iter().take(self.room) {
            let _ = writeln!(out, "\x1b[2K  {}", path_tail(name, room.saturating_sub(2)));
            painted += 1;
        }
        if running.len() > self.room {
            let _ = writeln!(out, "\x1b[2K  … and {} more", running.len() - self.room);
            painted += 1;
        }
        // No newline after the counts: the cursor stays on the line the next
        // paint measures from, and `\x1b[J` takes back whatever a taller block
        // left below it.
        let _ = write!(out, "\x1b[2K{}\x1b[J", head_within(&self.counts(), room));
        painted += 1;

        live.painted = painted;
        Self::write(&out);
    }

    /// How far along, in the words the reader is waiting for.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub(super) fn counts(&self) -> String {
        let done = self.done.load(Ordering::Relaxed);
        let elapsed = self.started.elapsed();
        // A rate is only worth quoting once there is one: the first few files
        // of a corpus are the ones perl is warming up on.
        let left = if done >= 8 && elapsed.as_secs() >= 1 {
            let per_file = elapsed.as_secs_f64() / done as f64;
            let remaining = per_file * self.total.saturating_sub(done) as f64;
            format!(", ~{} left", clock(remaining.max(0.0) as u64))
        } else {
            String::new()
        };
        format!(
            "  checked {done}/{}, violated {}, {}{left}",
            self.total,
            self.violated.load(Ordering::Relaxed),
            clock(elapsed.as_secs()),
        )
    }

    pub(super) fn write(text: &str) {
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(text.as_bytes());
        let _ = stderr.flush();
    }
}

/// Seconds as `m:ss`, which is what a wait is read in.
pub(super) fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}
