uniffi::setup_scaffolding!();

pub mod agent;
pub mod cli;
mod db;
mod error;
pub mod ffi;
mod github;
mod model;
mod peer;
pub mod previous;
mod search;
mod store;
mod transfer;

pub use error::CoreError;
pub use github::{GitHubComment, GitHubHttp, GitHubReply, GitHubRepo, GitHubSyncResult, GitHubTask};
pub use model::{
    Cycle, Lane, Module, NewProject, Pin, PinKind, Priority, Project, TaskChange, TaskItem, TaskKind, TaskLabel,
    TaskStatus, ThemeMode,
};
pub use search::SearchResults;
pub use store::ProjectStore;
pub use transfer::{ImportMode, ImportSummary};

/// The `openboard` command, for the app's executable when it starts under that name.
#[uniffi::export]
pub fn run_command_line(arguments: Vec<String>) -> i32 {
    cli::run(arguments)
}
