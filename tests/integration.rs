//! Consolidated integration tests so Cargo links one test binary and runs suites in parallel.
mod common;
#[path = "integration/desktop.rs"]
mod desktop;
#[path = "integration/folders_and_tools.rs"]
mod folders_and_tools;
#[path = "integration/indexing.rs"]
mod indexing;
#[path = "integration/ocr.rs"]
mod ocr;
#[path = "integration/office_archives.rs"]
mod office_archives;
#[path = "integration/shared_service.rs"]
mod shared_service;
