// Compile the connector's reader with its private test transport at the composition root,
// which already links the production writers and process supervisor.
include!("../../../af-connector/src/overlay.rs");

mod cases;
