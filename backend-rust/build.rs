/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-30
// `sqlx::migrate!` embeds migrations/ at compile time; without this, cargo would not rebuild
// for a new migration file.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
