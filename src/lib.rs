//! jirasync: bidirectional Jira <-> local file sync with three-way change detection.
//!
//! Layout is ports-and-adapters: `domain` is pure, `ports` defines the traits the
//! application needs, `adapters` implements them (acli CLI, REST, filesystem).

// Test names follow method_should_X_When_Y.
#![cfg_attr(test, allow(non_snake_case))]

pub mod adapters;
pub mod app;
pub mod auth;
pub mod config;
pub mod domain;
pub mod embedsrv;
pub mod ports;
pub mod search;
