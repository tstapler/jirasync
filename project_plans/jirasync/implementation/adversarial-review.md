# Adversarial Review: jirasync (self-review, single pass)

**Verdict**: CONCERNS (0 blockers)

## Concerns
- [ ] Volatile raw fields could mark every issue changed on re-pull — verify with a 2nd live pull; if volatile, compare a stable projection.
- [ ] acli cannot write parent/priority nor remove links — surface `Unsupported` as a clear per-field error, never silent drop.
- [ ] Link direction semantics for `acli link create` unverifiable without a write — flag UNVERIFIED in README.
- [ ] Incremental JQL w/ ORDER BY — strip/handle ordering clause; add safety margin for clock skew.
- [ ] Post-push local file must keep non-pushed local edits (allowlist-skipped) rather than clobber them.

## Minors
- No CSV index, JSONL only.
