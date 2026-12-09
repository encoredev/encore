# Invalid bucket lifecycle or retention config

An object storage bucket's lifecycle rules or retention settings violate cloud provider constraints.

## Why this happens

Encore validates bucket lifecycle and retention rules statically against the strictest limits enforced by Amazon S3 and Google Cloud Storage so misconfigurations fail immediately rather than halfway through a cloud deploy:

- **Numeric bounds**: all day counts and noncurrent version counts must be whole numbers between **1 and 36,500** (100 years).
- **Non-empty rules**: every lifecycle rule must specify at least one action (a storage-class transition, object deletion, or noncurrent-version cleanup).
- **Minimum 30-day transition window (S3 rule)**: transitioning to `infrequent` must happen at least **30 days** after object creation, and transitioning to `cold` in the same rule must happen at least **30 days after** `infrequent` (e.g., `infrequent: 30, cold: 60` is valid; `infrequent: 30, cold: 45` is rejected).
- **Deletion ordering**: `deleteAfterDays` / `DeleteAfterDays` / `delete_after_days` must be strictly **greater than** any storage-class transitions in the same rule.
- **Versioned-only rules**: noncurrent-version actions (`deleteNoncurrentAfterDays`, `keepNoncurrentVersions`) are only allowed on buckets declared with `versioned: true` (`Versioned: true`, `.versioned()`).
- **`auto` storage class**: buckets using storage class `"auto"` (intelligent tiering / Autoclass) cannot define manual storage-class transitions because the cloud provider manages transitions automatically.
- **Rule count limit**: at most **100 lifecycle rules** per bucket.
- **Retention protection**: retention days must be 1–36,500, and lifecycle rules cannot delete objects earlier than the bucket's retention period.

## How to fix

1. Ensure every transition to `infrequent` is `>= 30` days, every `cold` transition after `infrequent` is at least 30 days later, and any deletion is strictly later than all transitions and `>= retention.days`.
2. Enable `versioned` on the bucket if using noncurrent-version cleanup rules (or remove those fields on unversioned buckets).
3. Remove manual storage-class transition fields when using storage class `"auto"`.

## Workarounds

- **Short-lived objects (e.g., deleting temp files after 7 days)**: you cannot move objects to `infrequent` after 7 days because of S3's 30-day minimum, but you *can* set `deleteAfterDays: 7` directly without a storage-class transition!
- **Automated cost tiering without manual transition schedules**: set `storageClass` to `"auto"` and omit `moveToInfrequentAfterDays` / `moveToColdAfterDays` (you can still keep `deleteAfterDays` rules).

## Related

- [ENC0002: Invalid resource configuration](https://encore.dev/docs/errors/ENC0002) — non-literal lifecycle or retention expressions
- [ENC0008: Invalid field value](https://encore.dev/docs/errors/ENC0008) — valid `storageClass` values (`"standard"`, `"infrequent"`, `"cold"`, `"auto"`)
