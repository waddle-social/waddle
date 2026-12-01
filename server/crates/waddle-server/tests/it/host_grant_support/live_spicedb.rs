//! The disposable SpiceDB the live host-grant suites empty before each case.
//!
//! Emptying a store deletes every projection marker and witness in it,
//! which is what tells a production deployment that its database was
//! restored. A suite therefore empties only a store it marked itself: each
//! case writes a test-store marker beside the markers and witnesses as soon
//! as its replica has started, and a store that holds any projection marker
//! or witness (a journal head, a room binding, a position witness, a latch
//! or a witnessed epoch) without that marker is refused. Each suite run is
//! meant to have a SpiceDB endpoint of its own; the marker is the guard
//! against one that is not disposable after all.
