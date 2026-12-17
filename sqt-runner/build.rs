// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Stamps the commit and the `git describe` into the binary (SRS-CDR-001);
//! the decision and the git lookups live in `sqt_types::build_info`.
fn main() {
    sqt_types::build_info::emit_build_stamp();
}
