//! What a running turn tells whoever displays it.

use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Part of the answer.
    Text(String),
    /// Part of the model's reasoning.
    Reasoning(String),
    /// Work has started that may take a while.
    Busy,
    Idle,
    /// What the current work is, shown while busy.
    Status(String),
    /// A line to keep in the output.
    Note(String),
    /// The answer so far is void; another one follows.
    Restart,
}

pub type ProgressSender = UnboundedSender<Progress>;
