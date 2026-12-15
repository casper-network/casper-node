# Changelog

All notable changes to this project will be documented in this file.  The format is based on [Keep a Changelog].

[comment]: <> (Added:      new features)
[comment]: <> (Changed:    changes in existing functionality)
[comment]: <> (Deprecated: soon-to-be removed features)
[comment]: <> (Removed:    now removed features)
[comment]: <> (Fixed:      any bug fixes)
[comment]: <> (Security:   in case of vulnerabilities)

## [1.2.1]

### Changed

- Update `casper-types` to 7.1.1 (node release 2.2.2) and subsequently to 8.0.0 (node release 2.2.4).

### Added

- Add `InvalidTransactionDuplicateArg` (119) and `InvalidDeployDuplicateArg` (120) error codes for duplicate runtime argument names (node release 2.2.4).
* `ErrorCode` has a new code `117`

## [1.0.0] - 

### Added
* Initial release of node for Casper mainnet.