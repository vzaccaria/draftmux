//! pi and omp profiles: the agent folders Draftmux can run pi or omp with,
//! their default model, and the models each lists for them.
//!
//! pi profiles are the `~/.pi*/agent` folders plus folders the user added,
//! which are kept in Draftmux's `profiles.json`. Draftmux reads only a pi
//! profile's `settings.json`; logins stay with pi, which reports the models
//! it has credentials for through `pi --list-models`.
//!
//! omp profiles are `~/.omp/agent` and the named `~/.omp/profiles/*/agent`
//! folders. omp itself reports their models (`omp models --json`) and
//! defaults (`omp config list --json`).

mod models;
mod profiles;

pub use models::{Availability, ModelRef, availability, list_models, list_omp_models};
pub use profiles::{AddedProfiles, Defaults, OmpProfile, Profile, detect, detect_omp};
