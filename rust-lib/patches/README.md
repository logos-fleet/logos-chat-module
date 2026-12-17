# Patched crates (phone builds)

- `android_system_properties` 0.1.5: `new()` links bionic's `__system_property_find` and
  `__system_property_read_callback` (API 26+) instead of `dlopen("libc.so")` + `dlsym`, which
  `mobile-audit` refuses in a phone library (G900). Everything else is upstream's 0.1.5.
