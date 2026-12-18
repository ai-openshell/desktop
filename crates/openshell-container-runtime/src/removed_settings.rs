// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Settings the drivers still accept so that an old configuration gets a clear
//! message instead of an unknown-field error.

use openshell_core::config::SANDBOX_RUNTIME_IMAGE_ENV;

/// What to tell an operator whose configuration still sets the sandbox runtime
/// image. The image used to supply the sandbox binary. It no longer does.
pub const SANDBOX_RUNTIME_IMAGE_REMOVED: &str = "sandbox_runtime_image and \
     OPENSHELL_SANDBOX_RUNTIME_IMAGE no longer supply the sandbox binary; set \
     sandbox_runtime_path to a host file instead";

/// Whether the removed sandbox runtime image is set, in the driver's table or
/// through `OPENSHELL_SANDBOX_RUNTIME_IMAGE`.
#[must_use]
pub fn sandbox_runtime_image_is_set(table_value: Option<&str>) -> bool {
    is_set(table_value, std::env::var(SANDBOX_RUNTIME_IMAGE_ENV).ok())
}

fn is_set(table_value: Option<&str>, environment_value: Option<String>) -> bool {
    let present = |value: &str| !value.trim().is_empty();
    table_value.is_some_and(present) || environment_value.as_deref().is_some_and(present)
}

#[cfg(test)]
mod tests {
    use super::is_set;

    #[test]
    fn either_source_counts_and_empty_values_do_not() {
        assert!(!is_set(None, None));
        assert!(!is_set(Some(""), Some("  ".to_string())));
        assert!(is_set(Some("quay.io/example/sandbox:1"), None));
        assert!(is_set(None, Some("quay.io/example/sandbox:1".to_string())));
    }
}
