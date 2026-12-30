//! AI agents. An agent is described by its model, instructions, tools and team; it runs
//! as a workflow that [`compile`] writes from that description.

mod build;
mod chat;
mod compile;
mod condition;
pub(crate) mod config;
pub(crate) mod describe;
mod discovery;
pub(crate) mod events;
mod graph;
mod guardrails;
mod human;
mod models;
mod multi;
mod normalize;
mod plan;
mod plan_execute;
pub(crate) mod remote;
mod schema_subset;
mod scripts;
pub(crate) mod service;
mod skill;
pub(crate) mod task;
#[cfg(test)]
mod tests;
mod tools;
mod yaml;

use compile::compile;
pub(crate) use models::provider_status;
