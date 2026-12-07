# Changelog

<!-- Changelog template (remove empty sections on release of a version)
## Unreleased version

Released yyyy-mm-dd.

### Breaking changes
### New
### Bug fixes
### Other changes
### Documentation improvements
### Known issues
### Acknowledgements
-->

## Unreleased version

Released yyyy-mm-dd.

### New

- Detect unsupported policy settings and warn/abort. ([#44] and [#46] by
  @ximon18)
- Add `--force` option. ([#45] by @ximon18)
- Abort when run against a pre 2.x instance of OpenDNSSec. ([#48] by @ximon18)

### Bug fixes

- Fix broken MySQL connectivity. ([#49] by @ximon18)
- "Error: missing field @length". ([#61] by @ximon18, reported in [#59] by
  @bortzmeyer)
- Wrong algorithm determined for algorithm number 14. ([#63] by @ximon18)

### Other changes

- Add the git commit hash to the version output. (by @ximon18)
- Update to Cascade v0.1.0-beta4 policy file format. (by @ximon18)
- More renaming of kmip2pkcs11 to cascade-hsm-bridge. ([#56] by @ximon18)
- Use the new policy file subcrate from Cascade to enable upgrading to latest
  Cascade. ([#70] by @ximon18)

### Acknowledgements

Thanks to @bortzmeyer for testing Ods2Cascade and providing valuable feedback!

[#44]: https://github.com/NLnetLabs/ods2cascade/pull/44
[#45]: https://github.com/NLnetLabs/ods2cascade/pull/45
[#46]: https://github.com/NLnetLabs/ods2cascade/pull/46
[#48]: https://github.com/NLnetLabs/ods2cascade/pull/48
[#49]: https://github.com/NLnetLabs/ods2cascade/pull/49
[#56]: https://github.com/NLnetLabs/ods2cascade/pull/56
[#59]: https://github.com/NLnetLabs/ods2cascade/issues/59
[#61]: https://github.com/NLnetLabs/ods2cascade/pull/61
[#63]: https://github.com/NLnetLabs/ods2cascade/pull/63
[#70]: https://github.com/NLnetLabs/ods2cascade/pull/70
