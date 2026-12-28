//! What the programs share: the config and state folders ([`roots`]), and the calls whose failure is told on stderr
//! and never raised ([`best_effort`]). Standard library only.

pub mod best_effort;
pub mod roots;
