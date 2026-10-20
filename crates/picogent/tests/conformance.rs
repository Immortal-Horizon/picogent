//! The conformance suite, run against every implementation.
//!
//! The engine ships the in-memory implementation; the store ships the durable
//! one. Both run the same suite, so the contract between them is code rather
//! than a paragraph of prose — and a third implementation inherits it.

use picogent_engine::conformance;
use picogent_engine::log::Storage;
use std::sync::Arc;

/// The engine's in-memory implementation.
#[test]
fn the_in_memory_implementation_conforms() {
    let memory = Arc::new(picogent_engine::memory::Memory::new());
    let storage = picogent_engine::memory::storage(&memory);
    conformance::all(
        storage.log().as_ref(),
        storage.transcript().as_ref(),
        storage.inbox().as_ref(),
        storage.state().as_ref(),
    );
}

/// The store's durable implementation.
///
/// The store is a separate crate that depends on the engine, so this is where
/// the two meet — and the meeting is the suite.
#[test]
fn the_durable_implementation_conforms() {
    let store = Arc::new(picogent_store::Store::memory().expect("an in-memory database"));
    let storage: Arc<Storage> = picogent_store::ports::storage(&store);
    conformance::all(
        storage.log().as_ref(),
        storage.transcript().as_ref(),
        storage.inbox().as_ref(),
        storage.state().as_ref(),
    );
}

/// Every port has an implementation, and the engine carries one of each.
///
/// A port that nothing implements is a port a consumer has been handed and
/// told to go and write. The engine's own are the fallback, and the store's
/// are the reference.
#[test]
fn every_port_has_an_implementation() {
    let memory = Arc::new(picogent_engine::memory::Memory::new());
    let storage = picogent_engine::memory::storage(&memory);
    // Naming each one is the check: a port with no implementation cannot be
    // named here.
    let _ = storage.log();
    let _ = storage.transcript();
    let _ = storage.inbox();
    let _ = storage.state();
}
