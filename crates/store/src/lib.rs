//! `pij-store` — persistence behind the Registry, Spine and Queue ports.
//!
//! SQLite through sqlx (workshop 001 R1), with the migrations compiled into the
//! binary and run at boot. The only crate in the workspace that speaks SQL: if
//! another crate needs data, it needs a port, not a connection.

#![deny(missing_docs)]

pub mod background;
pub mod claims;
pub mod community;
mod compactions;
pub mod decisions;
pub mod dispatch;
pub mod fleet;
pub mod governance;
pub mod held;
mod idle_nudges;
pub mod migrate;
pub mod orchestration;
pub mod outputs;
pub mod plugins;
pub mod queue;
pub mod registry;
mod role_assertion;
pub mod role_requests;
pub mod spine;
mod stalls;
pub mod status;
pub mod steering;

pub use claims::{Claim, ClaimKey, DeliveryCommit, DeliveryNote, DeliveryRecord, ReleaseOutcome};
pub use community::{
    Assignment, AssignmentCommit, CONTEXT_COMPACTIONS, CONTEXT_HOLDINGS, CommunityPointer,
    ContextAssignments,
};
pub use governance::GovernanceOutcome;
pub use held::{HELD_FLAG_LIMIT, HELD_FLAG_SECS, HeldDelivery};
pub use idle_nudges::{InFlight, NudgeWork, OpenRequest};
pub use migrate::{SCHEMA_VERSION, StorePool, open, require_current_schema, schema_version};
pub use orchestration::{
    BatonLease, DispatchAck, LeaseClaim, SpawnRecordOutcome, SqliteOrchestration, StreamReservation,
};
pub use outputs::{CommunityOutput, OUTPUT_KINDS};
pub use queue::SqliteQueue;
pub use registry::SqliteRegistry;
pub use role_assertion::{PRIME_OVERRIDE_EVENT, Placement, PlacementCommit, prime_override_event};
pub use role_requests::{
    CARRIED_EVENT, CARRY_STARTED_EVENT, CarriedMail, CloseOutcome, ClosedOrOpen, ClosedRoleRequest,
    LIMIT_CLAIM_LEASE_MS, LimitClaim, LimitStage, REQUESTS_LIST_LIMIT, ReplyMode, RequestState,
    RoleRequest, WITHDRAWN_EVENT, Withdrawal, native_boundary_reason,
};
pub use spine::SqliteSpine;
pub use steering::SteeringSetting;
