//! Container smoke matrix planning and judgement.

mod backend;
mod plan;
mod report;
mod run;

pub use backend::{
    ArtifactMount, Backend, Budget, Capabilities, Container, CreateRequest, Execution, Owner,
};
pub use plan::{Architecture, Network, Plan, Step};
pub use report::{
    CellResult, CellVerdict, Cleanup, Report, StepExit, StepOutcome, StepResult, SummaryEvidence,
};
pub use run::RunOptions;
