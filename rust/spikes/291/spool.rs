//! BT-003 FR-88. File budget and stopped-saving controls, test build only.
use super::replay::{Birth, Decoder, Memory};
use crate::split::recovery::Saving;
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;
const M: usize = 1 << 20;
const SEAT: usize = 64 * M;
const AREA: usize = 256 * M;

#[path = "spool_test.rs"]
mod tests;
