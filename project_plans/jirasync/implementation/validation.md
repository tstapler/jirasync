# Validation Plan: jirasync

| Requirement | Test | Type | Scenario |
|---|---|---|---|
| REQ3 status/merge matrix | merge::classify_should_report_{up_to_date,local_only,fast_forward,first_sync,merged,conflict} | Unit | all six outcomes |
| REQ2 pull | app::pull_should_write_issue_and_index_and_base_When_first_sync | Integration (fake backend, tempdir) | happy |
| REQ2 pull | app::pull_should_skip_local_only_edit / write_conflict_json | Integration | error/edge |
| REQ2 incremental | app::incremental_jql_should_append_updated_clause_and_strip_order_by | Unit | |
| REQ4 push | app::push_plan_should_filter_non_allowlisted_fields | Integration | allowlist |
| REQ4 push | app::push_dry_run_should_not_call_backend_writes | Integration | dry-run |
| REQ4 push | app::push_should_refuse_When_remote_drifted_on_same_field | Integration | conflict |
| REQ4 create | app::push_should_create_new_local_issue_and_rename_file | Integration | create |
| REQ5 acli | acli::edit_args / transition_args / create_args / read_only_guard | Unit (fake runner) | |
| REQ5 rest | rest::request bodies, token redaction | Unit | |
| REQ6 | retry::should_retry_on_rate_limit_then_succeed / give_up_after_max | Unit | |
| REQ2 store | store::write_atomic_leaves_no_tmp | Unit | |
Coverage: every numbered requirement has >=1 test; gate: PASS.
