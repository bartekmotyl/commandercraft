//! Long file operations run on a background thread; the UI shows their progress, can cancel, and
//! answers the operation's questions (a file exists; something failed). While a question is open
//! the worker waits for the answer.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use commandercraft_core::ops::{Conflict, OnConflict, OnError, Report, Reporter};

#[derive(Default, Clone)]
pub struct Progress {
    pub current: String,
    pub files_total: u64,
    pub files_seen: u64,
    pub bytes_total: u64,
    pub bytes_done: u64,
}

/// What the running operation asks.
#[derive(Clone, Debug)]
pub enum Question {
    /// A file with the target's name exists.
    Conflict(Conflict),
    /// Something failed: what (a path) and why.
    Error { what: String, message: String },
}

/// The user's answer to a [`Question`]. The "all" answers stay in force for the rest of the job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Overwrite,
    OverwriteAll,
    Retry,
    Skip,
    SkipAll,
    Cancel,
}

pub struct Job {
    pub title: String,
    progress: Arc<Mutex<Progress>>,
    result: Arc<Mutex<Option<Report>>>,
    cancel: Arc<AtomicBool>,
    question: Arc<Mutex<Option<Question>>>,
    answers: Sender<Answer>,
    /// Failures the user chose to skip (they need no list at the end).
    skipped_by_user: Arc<Mutex<usize>>,
    pub started: Instant,
}

impl Job {
    pub fn spawn(title: impl Into<String>, ctx: egui::Context, work: impl FnOnce(&mut dyn Reporter) -> Report + Send + 'static) -> Job {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let result = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let question = Arc::new(Mutex::new(None));
        let skipped_by_user = Arc::new(Mutex::new(0));
        let (answers, answer_rx) = channel();
        let mut reporter = SharedReporter {
            progress: progress.clone(),
            cancel: cancel.clone(),
            question: question.clone(),
            answers: answer_rx,
            skipped_by_user: skipped_by_user.clone(),
            conflict_all: None,
            skip_all_errors: false,
            ctx: ctx.clone(),
            last_repaint: Instant::now(),
        };
        let result_slot = result.clone();
        std::thread::spawn(move || {
            let report = work(&mut reporter);
            if let Ok(mut slot) = result_slot.lock() {
                *slot = Some(report);
            }
            ctx.request_repaint();
        });
        Job { title: title.into(), progress, result, cancel, question, answers, skipped_by_user, started: Instant::now() }
    }

    pub fn progress(&self) -> Progress {
        self.progress.lock().map(|p| p.clone()).unwrap_or_default()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelling(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// The question the operation is waiting on, if any.
    pub fn question(&self) -> Option<Question> {
        self.question.lock().ok().and_then(|q| q.clone())
    }

    /// Answer the open question (the worker continues).
    pub fn answer(&self, answer: Answer) {
        if let Ok(mut q) = self.question.lock() {
            *q = None;
        }
        let _ = self.answers.send(answer);
    }

    /// How many failures the user skipped when asked.
    pub fn skipped_by_user(&self) -> usize {
        self.skipped_by_user.lock().map(|n| *n).unwrap_or(0)
    }

    /// The report, once the work is done.
    pub fn take_result(&self) -> Option<Report> {
        self.result.lock().ok().and_then(|mut r| r.take())
    }
}

struct SharedReporter {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    question: Arc<Mutex<Option<Question>>>,
    answers: Receiver<Answer>,
    skipped_by_user: Arc<Mutex<usize>>,
    /// "Overwrite all" / "Skip all" for conflicts.
    conflict_all: Option<OnConflict>,
    /// "Skip all" for failures.
    skip_all_errors: bool,
    ctx: egui::Context,
    last_repaint: Instant,
}

impl SharedReporter {
    fn update(&mut self, f: impl FnOnce(&mut Progress)) {
        if let Ok(mut p) = self.progress.lock() {
            f(&mut p);
        }
        if self.last_repaint.elapsed() > Duration::from_millis(50) {
            self.last_repaint = Instant::now();
            self.ctx.request_repaint();
        }
    }

    /// Show the question and wait for the answer (Cancel if the window went away).
    fn ask(&mut self, q: Question) -> Answer {
        if self.cancel.load(Ordering::Relaxed) {
            return Answer::Cancel;
        }
        if let Ok(mut slot) = self.question.lock() {
            *slot = Some(q);
        }
        self.ctx.request_repaint();
        let answer = self.answers.recv().unwrap_or(Answer::Cancel);
        if answer == Answer::Cancel {
            self.cancel.store(true, Ordering::Relaxed);
        }
        answer
    }

    fn count_user_skip(&self) {
        if let Ok(mut n) = self.skipped_by_user.lock() {
            *n += 1;
        }
    }
}

impl Reporter for SharedReporter {
    fn totals(&mut self, files: u64, bytes: u64) {
        self.update(|p| {
            p.files_total = files;
            p.bytes_total = bytes;
        });
    }
    fn file(&mut self, name: &str) {
        self.update(|p| {
            p.current = name.to_string();
            p.files_seen += 1;
        });
    }
    fn bytes(&mut self, n: u64) {
        self.update(|p| p.bytes_done += n);
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn conflict(&mut self, conflict: &Conflict) -> OnConflict {
        if let Some(all) = self.conflict_all {
            return all;
        }
        match self.ask(Question::Conflict(conflict.clone())) {
            Answer::Overwrite => OnConflict::Overwrite,
            Answer::OverwriteAll => {
                self.conflict_all = Some(OnConflict::Overwrite);
                OnConflict::Overwrite
            }
            Answer::SkipAll => {
                self.conflict_all = Some(OnConflict::Skip);
                OnConflict::Skip
            }
            Answer::Skip | Answer::Retry => OnConflict::Skip,
            Answer::Cancel => OnConflict::Cancel,
        }
    }

    fn error(&mut self, what: &str, error: &io::Error) -> OnError {
        if self.skip_all_errors {
            self.count_user_skip();
            return OnError::Skip;
        }
        match self.ask(Question::Error { what: what.to_string(), message: error.to_string() }) {
            Answer::Retry => OnError::Retry,
            Answer::SkipAll => {
                self.skip_all_errors = true;
                self.count_user_skip();
                OnError::Skip
            }
            Answer::Skip | Answer::Overwrite | Answer::OverwriteAll => {
                self.count_user_skip();
                OnError::Skip
            }
            Answer::Cancel => OnError::Cancel,
        }
    }
}
