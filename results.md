test replays_parse_int ... ok
test replays_refactor_whitespace ... ok
test replays_rename_format_row ... FAILED
test replays_truncate ... ok
test replays_format_table ... ok
test replays_slugify ... ok
test replays_unique ... ok

failures:

---- replays_package_exports stdout ----

thread 'replays_package_exports' (8059611) panicked at crates/keel-evals/tests/replay.rs:159:5:
assertion `left == right` failed: package-exports: error: invalid_request: cassette miss: expected interaction 4 (/chat/completions): body differs at .messages[14].content: "ERROR: patch parse error at patch line 23: hunk declares 11… != "applied 1 hunk to 1 file: +9 -4\n- keeltoy/__init__.py: 1 h… (http 422); cassette miss: interaction 4 (/chat/completions): body differs at .messages[14].content: "ERROR: patch parse error at patch line 23: hunk declares 11… != "applied 1 hunk to 1 file: +9 -4\n- keeltoy/__init__.py: 1 h…
  left: Failed
 right: Passed
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- replays_rename_format_row stdout ----

thread 'replays_rename_format_row' (8059947) panicked at crates/keel-evals/tests/replay.rs:159:5:
assertion `left == right` failed: rename-format-row: error: invalid_request: cassette miss: expected interaction 4 (/chat/completions): body differs at .messages[11].content: "ERROR: patch parse error at patch line 24: the hunk at patc… != "applied 2 hunks to 2 files: +3 -3\n- keeltoy/report.py: 1 h… (http 422); cassette miss: interaction 4 (/chat/completions): body differs at .messages[11].content: "ERROR: patch parse error at patch line 24: the hunk at patc… != "applied 2 hunks to 2 files: +3 -3\n- keeltoy/report.py: 1 h…
  left: Failed
 right: Passed


failures:
    replays_package_exports
    replays_rename_format_row

test result: FAILED. 11 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.31s

error: test failed, to rerun pass `-p keel-evals --test replay`
➜  keel-harness git:(m13-plan-mode) ✗ clean
zsh: command not found: clean
➜  keel-harness git:(m13-plan-mode) ✗ clear
➜  keel-harness git:(m13-plan-mode) ✗ cargo test -p keel-core --tests && cargo test -p keel-cli --tests
   Compiling ring v0.17.14
   Compiling rustls v0.23.46
   Compiling rustls-webpki v0.103.17
   Compiling tokio-rustls v0.26.6
   Compiling hyper-rustls v0.27.10
   Compiling reqwest v0.12.28
   Compiling keel-tools v0.1.0 (/Users/kevinananda/Codes/keel-harness/crates/keel-tools)
   Compiling keel-llm-route v0.1.0 (/Users/kevinananda/Codes/keel-harness/crates/keel-llm-route)
   Compiling keel-testkit v0.1.0 (/Users/kevinananda/Codes/keel-harness/crates/keel-testkit)
   Compiling keel-core v0.1.0 (/Users/kevinananda/Codes/keel-harness/crates/keel-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 14.75s
     Running unittests src/lib.rs (target/debug/deps/keel_core-4de479cc0d96aadf)

running 117 tests
test assemble::tests::deltas_are_overridden_by_authoritative_end_events ... ok
test assemble::tests::tool_arguments_are_authoritative_at_the_end ... ok
test budget::tests::an_empty_failed_set_is_not_treated_as_a_shrink ... ok
test assemble::tests::an_error_keeps_partial_content ... ok
test budget::tests::a_repeat_stall_counts_identical_calls_and_resets_after_a_mutation ... ok
test budget::tests::the_benchmark_preset_enables_every_rule_and_plain_chat_does_not ... ok
test budget::tests::environment_values_override_the_baseline_and_bad_values_fail ... ok
test budget::tests::the_reserve_prompt_waits_below_the_reserve_and_needs_no_mutation ... ok
test assemble::tests::provenance_is_attached_to_model_parts_only ... ok
test budget::tests::unshrunk_failures_reset_on_a_strict_subset_or_a_pass ... ok
test budget::tests::a_workspace_scan_sees_a_new_file ... ok
test builder::tests::unimplemented_protocols_fail_with_a_typed_error ... ok
test builder::tests::provider_notes_do_not_leak_into_route_selection ... ok
test builder::tests::builds_a_responses_route_for_an_openai_reasoning_model ... ok
test builder::tests::builds_a_chat_route_for_a_gateway_model ... ok
test builder::tests::builds_an_anthropic_route_end_to_end ... ok
test builder::tests::builds_openai_codex_route_and_rejects_chat_models ... ok
test builder::tests::catalog_credentials_name_a_store_key ... ok
test code_mode::tests::catalog_lookup_supports_batch_names_and_auto_additional_schemas ... ok
test code_mode::tests::omits_script_tools_when_only_documented_builtins_are_in_scope ... ok
test code_mode::tests::includes_builtin_contracts_only_for_in_scope_tools ... ok
test compact::tests::a_small_window_keeps_the_newest_messages_that_fit ... ok
test compact::tests::a_tool_result_never_crosses_the_cut_without_its_call ... ok
test compact::tests::only_plain_user_messages_are_kept_verbatim ... ok
test compact::tests::the_newest_user_message_is_kept_even_over_the_budget ... ok
test compact::tests::the_summary_budget_uses_the_room_left_in_the_window ... ok
test compact::tests::the_summary_message_always_starts_with_the_handoff_prefix ... ok
test compact::tests::the_user_budget_is_capped_by_the_window_fraction_and_the_codex_limit ... ok
test compact::tests::the_view_keeps_recent_user_messages_in_order_then_the_summary ... ok
test hooks::tests::bash_matchers_from_both_harnesses_match_the_keel_tool ... ok
test hooks::tests::an_exit_zero_json_deny_blocks_and_names_the_decision ... ok
test instructions::tests::deduplicates_symlinked_instruction_files ... ok
test hooks::tests::settings_and_hooks_json_contribute_command_hooks ... ok
test hooks::tests::a_top_level_codex_event_and_a_bad_file_are_handled ... ok
test code_mode::tests::handles_undefined_properties_without_panicking ... ok
test instructions::tests::ignores_directories_named_like_instruction_files ... ok
test instructions::tests::empty_workspace_loads_nothing ... ok
test instructions::tests::enforces_total_byte_cap_and_warns_cleanly ... ok
test code_mode::tests::blocks_eval_and_function_constructor ... ok
test instructions::tests::truncates_multibyte_utf8_on_char_boundary ... ok
test prompt::tests::a_legacy_session_without_a_recorded_prompt_takes_appended_text_alone ... ok
test prompt::tests::a_stored_prompt_is_used_as_is ... ok
test prompt::tests::appended_text_after_a_stored_prompt_does_not_add_the_default ... ok
test prompt::tests::appended_text_follows_the_default_after_a_clear_separator ... ok
test instructions::tests::skips_empty_and_whitespace_only_files ... ok
test prompt::tests::default_working_rules_omit_opening_identity_and_keep_grounding_rules ... ok
test instructions::tests::skips_invalid_utf8_with_warning ... ok
test prompt::tests::plan_mode_prompt_matches_bash_availability ... ok
test prompt::tests::the_default_prompt_names_keel_and_the_agent_role ... ok
test run::tests::code_call_summary_prefers_non_empty_label_over_default ... ok
test skills::tests::a_folded_description_and_when_to_use_join_the_listing_text ... ok
test skills::tests::a_missing_name_uses_the_directory_and_a_missing_description_uses_the_body ... ok
test skills::tests::a_skill_file_yields_name_description_and_body ... ok
test code_mode::tests::accepts_top_level_await_and_surfaces_rejected_errors ... ok
test code_mode::tests::evaluates_expression_return_and_console_output ... ok
test store::tests::a_bash_cwd_record_is_auxiliary_and_the_newest_one_wins ... ok
test instructions::tests::without_git_root_only_scans_workspace_directory ... ok
test store::tests::a_cache_policy_round_trips_in_the_header ... ok
test instructions::tests::loads_global_repo_workspace_and_local_in_specificity_order ... ok
test store::tests::a_half_written_last_line_is_dropped ... ok
test store::tests::a_compaction_record_replaces_the_view_and_later_messages_append ... ok
test store::tests::a_log_round_trips_its_header_and_messages ... ok
test store::tests::a_compaction_record_round_trips_working_memory_and_its_counters ... ok
test store::tests::a_newer_log_version_is_refused ... ok
test store::tests::a_log_without_a_bash_cwd_record_starts_with_no_directory ... ok
test store::tests::a_version_2_compaction_record_still_loads_without_working_memory ... ok
test store::tests::an_empty_directory_has_no_latest_session ... ok
test store::tests::a_version_3_log_starts_without_a_bash_directory ... ok
test store::tests::a_test_status_record_is_auxiliary_and_leaves_history_unchanged ... ok
test store::tests::a_version_1_log_still_loads ... ok
test skills::tests::discovery_reads_workspace_and_user_dirs_and_the_project_wins ... ok
test store::tests::create_refuses_a_symlink_at_the_log_path ... ok
test store::tests::corruption_before_the_last_line_is_reported ... ok
test store::tests::the_project_directory_is_stable_and_separates_projects ... ok
test store::tests::timestamps_render_utc ... ok
test subagent::catalog::tests::builtins_include_four_standard_roles ... ok
test store::tests::open_and_read_refuse_a_symlink_log ... ok
test store::tests::list_orders_sessions_and_latest_picks_the_newest ... ok
test subagent::catalog::tests::listing_in_plan_mode_omits_write_agents ... ok
test store::tests::the_latest_compaction_record_wins ... ok
test subagent::sources::tests::evidence_is_bounded_deduplicated_and_contains_no_file_contents ... ok
test store::tests::symlinked_session_directory_is_followed_and_not_chmodded ... ok
test test_loop::tests::a_failure_without_a_known_shape_still_records_the_output_tail ... ok
test test_loop::tests::a_failure_with_parsed_names_keeps_the_existing_verification_wording ... ok
test test_loop::tests::a_failure_without_parsed_names_is_not_reported_as_zero_failures ... ok
test test_loop::tests::a_passing_run_clears_the_failure_details ... ok
test test_loop::tests::cargo_failure_keeps_the_failing_test_name ... ok
test store::tests::create_sets_0700_dir_and_0600_file_modes ... ok
test test_loop::tests::django_runtests_failures_keep_the_unittest_names ... ok
test test_loop::tests::ordinary_commands_are_not_test_commands ... ok
test test_loop::tests::django_runtests_commands_are_recognised ... ok
test test_loop::tests::pytest_failure_keeps_the_name_and_an_assertion_excerpt ... ok
test test_loop::tests::the_verification_prompt_asks_for_the_missing_test ... ok
test test_loop::tests::the_command_argument_is_the_only_source ... ok
test test_loop::tests::unittest_failures_are_named ... ok
test tokens::tests::a_message_carries_a_fixed_overhead ... ok
test test_loop::tests::test_commands_are_recognised_through_wrappers ... ok
test tokens::tests::an_image_is_charged_flat_not_by_its_base64_length ... ok
test test_loop::tests::working_memory_names_the_latest_failure ... ok
test tokens::tests::empty_text_costs_nothing ... ok
test tokens::tests::content_kind_does_not_change_the_text_rate ... ok
test tokens::tests::estimates_grow_with_content ... ok
test tokens::tests::the_request_estimate_adds_system_and_tools ... ok
test tokens::tests::the_text_rate_is_one_token_per_three_bytes_rounded_up ... ok
test tokens::tests::tool_calls_and_results_include_ids_and_payloads ... ok
test working_memory::tests::a_leading_json_object_splits_at_the_end_of_the_value ... ok
test working_memory::tests::a_malformed_or_missing_block_falls_back_to_the_whole_response ... ok
test working_memory::tests::a_second_merge_keeps_a_fact_recorded_before_the_first ... ok
test working_memory::tests::bash_commands_keep_their_exit_status_and_first_output_line ... ok
test working_memory::tests::the_rendered_block_is_stable ... ok
test working_memory::tests::the_size_limit_drops_oldest_commands_then_oldest_files ... ok
test working_memory::tests::successful_writes_and_edits_are_deduplicated_ordered_and_capped ... ok
test subagent::catalog::tests::parses_claude_markdown_and_codex_toml_with_precedence ... ok
test working_memory::tests::every_narrative_field_is_capped ... ok
test subagent::worktree::tests::non_git_directory_returns_actionable_error ... ok
test code_mode::tests::enforces_loop_limit_even_inside_try_catch ... ok
test subagent::worktree::tests::clean_worktree_is_removed_and_dirty_worktree_is_retained ... ok

test result: ok. 117 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.36s

     Running tests/budget.rs (target/debug/deps/budget-6593e8bc8d8c935d)

running 16 tests
test a_task_deadline_stops_at_the_next_turn_boundary ... ok
test a_failure_or_cancellation_is_never_relabelled_premature ... ok
test a_sympy_shaped_run_stalls_before_the_cap_and_names_the_signal ... ok
test an_end_turn_without_a_mutation_is_premature ... ok
test every_stop_path_has_a_distinct_label_and_a_harness_cut_is_not_end_turn ... ok
test a_repeated_call_stall_fires_at_k_and_not_one_below ... ok
test plain_chat_emits_no_progress_event_and_has_no_guard ... ok
test a_no_progress_stall_fires_at_the_threshold_and_not_one_turn_below ... ok
test a_mutation_without_a_visible_test_is_premature_only_when_tests_are_expected ... ok
test a_workspace_change_from_bash_counts_even_without_a_mutation_tool ... ok
test progress_is_one_event_per_turn_with_per_phase_counters ... ok
test the_soft_budget_message_is_never_sent_after_a_mutation ... ok
test the_soft_budget_message_appears_once_at_the_reserve_boundary ... ok
test a_converging_run_that_mutates_early_and_investigates_is_not_stopped ... ok
test a_sphinx_shaped_first_empty_attempt_does_not_block_the_retry ... ok
test an_unshrunk_test_failure_stall_fires_at_m_and_not_one_below ... ok

test result: ok. 16 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.20s

     Running tests/compaction.rs (target/debug/deps/compaction-9542e0a624f5f2d0)

running 26 tests
test a_malformed_structured_block_falls_back_without_losing_observed_facts ... ok
test a_compacted_view_that_exactly_fills_the_window_is_rejected ... ok
test a_resumed_session_carries_its_working_memory_on_the_first_request ... ok
test a_session_that_never_compacted_sends_no_working_memory ... ok
test a_compacted_view_that_cannot_fit_fails_clearly ... ok
test a_mid_stream_context_overflow_compacts_and_retries ... ok
test a_context_overflow_compacts_once_and_retries ... ok
test a_mid_stream_overflow_keeps_the_newest_user_message_over_budget ... ok
test a_summary_request_that_cannot_fit_fails_without_sending ... ok
test a_second_mid_stream_overflow_is_a_normal_failure ... ok
test a_truncated_summary_fails_clearly ... ok
test a_second_context_overflow_is_a_normal_failure ... ok
test a_view_fit_failure_names_the_output_budget_when_it_alone_is_too_large ... ok
test kept_user_messages_stay_strictly_under_the_budget ... ok
test a_view_fit_failure_names_a_pending_input_that_does_not_fit ... ok
test a_small_catalog_entry_drives_the_trigger ... ok
test an_available_user_message_budget_boundary_still_compacts ... ok
test a_threshold_then_overflow_compaction_reports_both ... ok
test an_anthropic_compaction_summary_never_carries_cache_fields ... ok
test the_compacted_view_drops_calls_and_results_together ... ok
test compaction_happens_at_the_trigger_boundary_and_not_before ... ok
test summary_usage_does_not_inflate_the_next_trigger ... ok
test the_summary_request_uses_the_session_route_and_offers_no_tools ... ok
test two_compactions_keep_a_fact_recorded_before_the_first ... ok
test resuming_a_compacted_session_sends_the_same_request ... ok
test a_long_session_keeps_going_past_the_window ... ok

test result: ok. 26 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s

     Running tests/plan_mode.rs (target/debug/deps/plan_mode-d3769d577e9b019c)

running 8 tests
test plan_mode_omits_bash_guidance_when_bash_is_not_advertised ... ok
test plan_mode_advertises_read_only_tools_plus_bash_and_injects_prompt ... ok
test plan_mode_blocks_mutating_tools_without_asking_for_permission ... ok
test plan_mode_allows_reads_and_blocks_file_edits_even_with_allow_all ... ok
test plan_mode_prompt_override_replaces_default_and_cleans_up_on_toggle ... ok
test plan_mode_toggles_off_and_back_on_between_turns ... ok
test plan_mode_bash_still_checks_permissions ... ok
test plan_mode_bash_runs_in_read_only_sandbox_and_blocks_workspace_writes ... ok

test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s

     Running tests/run.rs (target/debug/deps/run-42dc9d7765ffc0b9)

running 39 tests
test a_cancelled_harness_never_calls_the_model ... ok
test a_decode_failure_is_not_retried ... ok
test a_harness_advertises_its_registry_tools ... ok
test a_session_cache_policy_reaches_the_wire_request ... ok
test a_denied_tool_returns_an_error_result_without_running ... ok
test a_non_empty_session_tool_list_is_kept ... ok
test a_session_object_policy_places_exact_anthropic_pointers ... ok
test a_retryable_failure_replays_the_turn_without_duplicating_input ... ok
test a_compaction_emits_one_status_event ... ok
test a_compacted_tool_turn_leaves_no_orphan_result ... ok
test a_text_only_target_gets_the_placeholder_instead_of_the_image ... ok
test a_session_log_holds_tool_results_in_order ... ok
test an_unknown_tool_returns_an_error_result ... ok
test an_image_outcome_is_sent_in_a_follow_up_user_message ... ok
test a_tracked_test_failure_survives_compaction ... ok
test cancellation_mid_stream_stops_reading_the_stream ... ok
test code_mode_accepts_optional_labels_and_keeps_native_ui_tools ... ok
test code_mode_bounds_loops_and_child_calls_and_returns_errors ... ok
test code_mode_cancellation_closes_the_script_turn ... ok
test a_timed_out_tool_returns_an_error_result_and_the_loop_continues ... ok
test cancellation_during_a_tool_leaves_a_complete_transcript ... ok
test cancellation_during_backoff_stops_the_run ... ok
test cancellation_inside_a_parallel_batch_leaves_one_result_per_call ... ok
test an_idle_timeout_after_partial_output_replays_at_the_turn_boundary ... ok
test executes_a_tool_and_replays_its_output ... ok
test code_mode_enforces_scope_and_checks_permissions_per_child ... ok
test parallel_safe_tools_run_concurrently_and_keep_call_order ... ok
test retries_stop_at_max_attempts ... ok
test code_mode_uses_native_results_on_responses_and_anthropic ... ok
test the_pre_final_reminder_is_opt_in ... ok
test the_pre_final_reminder_fires_once_and_does_not_loop ... ok
test the_turn_budget_stops_a_model_that_keeps_calling_tools ... ok
test code_mode_composes_real_tools_and_only_replays_the_script_result ... ok
test two_view_image_calls_in_one_batch_produce_two_messages_in_call_order ... ok
test parallel_batches_larger_than_eight_keep_order_across_chunks ... ok
test cancellation_before_a_parallel_batch_matches_the_sequential_loop ... ok
test parallel_results_match_a_sequential_run ... ok
test an_unsafe_call_is_a_barrier_between_safe_calls ... ok
test code_mode_tracks_mutations_tests_and_compaction_facts_across_resume ... ok

test result: ok. 39 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.50s

     Running tests/session.rs (target/debug/deps/session-7161078545b66d68)

running 12 tests
test a_resumed_prompt_is_kept_without_the_default ... ok
test a_sink_sees_every_message_that_enters_history ... ok
test a_mid_stream_failure_keeps_partial_output ... ok
test a_session_without_host_text_carries_the_default_prompt ... ok
test a_legacy_session_without_a_recorded_prompt_takes_appended_text_alone ... ok
test a_legacy_session_without_a_recorded_prompt_sends_no_system_message ... ok
test pre_stream_failures_leave_history_untouched ... ok
test a_session_log_holds_the_transcript_of_a_turn ... ok
test connection_failures_do_not_commit_user_input ... ok
test a_tool_loop_replays_a_synthesized_result ... ok
test appended_host_text_follows_the_default_prompt ... ok
test appending_to_a_resumed_prompt_does_not_add_the_default ... ok

test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

     Running tests/skills_hooks.rs (target/debug/deps/skills_hooks-4d8b0ac556f9800d)

running 3 tests
test a_skill_is_listed_in_the_prompt_and_loading_returns_its_body ... ok
test a_pre_tool_hook_that_exits_nonzero_blocks_the_tool_and_names_the_hook ... ok
test a_pre_tool_hook_that_exits_zero_allows_bash ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s

     Running tests/subagents.rs (target/debug/deps/subagents-b3d9bb05f8ba7fbd)

running 12 tests
test custom_agent_cannot_escalate_beyond_parent_tools ... ok
test plan_mode_allows_read_only_subagent_and_refuses_write_subagent ... ok
test explore_subagent_isolates_context_rolls_up_usage_and_emits_live_events ... ok
test parallel_subagents_preserve_call_order ... ok
test resume_continues_prior_subagent_history_and_persists_session_logs ... ok
test max_depth_two_allows_grandchild_and_blocks_depth_three ... ok
test subagent_config_excluded_tools_strips_tools_from_children ... ok
test unknown_model_override_returns_actionable_error ... ok
test subagent_start_hook_can_block_and_inject_context ... ok
test cancellation_propagates_to_running_subagent ... ok
test capped_explore_hands_source_locations_back_to_parent ... ok
test worktree_isolation_keeps_dirty_branch_and_cleans_empty_worktree ... ok

test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.31s

     Running tests/test_loop.rs (target/debug/deps/test_loop-c5b24cbfb8d7e32d)

running 3 tests
test end_turn_on_max_turns_does_not_inject_verify_prompt_or_report_max_turns ... ok
test a_bug_fix_that_runs_the_test_passes_and_records_both_runs ... ok
test a_failing_command_that_is_not_a_test_run_does_not_become_a_test_status ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.33s

   Compiling keel-mcp v0.1.0 (/Users/kevinananda/Codes/keel-harness/crates/keel-mcp)
   Compiling keel-cli v0.1.0 (/Users/kevinananda/Codes/keel-harness/crates/keel-cli)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 4.40s
     Running unittests src/main.rs (target/debug/deps/keel-b5c5c592aa0ccd72)

running 18 tests
test indicator::tests::enabled_requires_a_terminal_and_no_mcp_debug_lines ... ok
test indicator::tests::disabled_state_never_paints ... ok
test indicator::tests::a_partial_line_is_not_overwritten ... ok
test indicator::tests::activity_restarts_the_quiet_window ... ok
test indicator::tests::a_redirected_stdout_does_not_mark_a_terminal_line ... ok
test indicator::tests::a_new_attempt_resets_the_retry_label_and_elapsed ... ok
test indicator::tests::begin_turn_resets_the_previous_phase_and_line_state ... ok
test indicator::tests::a_parallel_batch_stays_on_a_tool_until_the_last_result ... ok
test indicator::tests::end_text_line_skips_the_newline_only_after_a_fresh_line ... ok
test indicator::tests::finish_clears_and_stays_silent ... ok
test indicator::tests::frames_cycle_in_order ... ok
test indicator::tests::label_follows_the_phase ... ok
test indicator::tests::stays_silent_until_the_threshold ... ok
test indicator::tests::suspend_clears_and_resume_restarts_the_window ... ok
test indicator::tests::long_tool_names_are_clamped ... ok
test indicator::tests::subagent_phase_tracks_active_subagents_and_restores_previous_phase ... ok
test tests::resolve_cli_route_rejects_openai_oauth_for_non_openai_or_chat_models ... ok
test tests::resolve_cli_route_auto_selects_openai_oauth_for_luna_when_no_api_key ... ok

test result: ok. 18 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s

     Running tests/auth.rs (target/debug/deps/auth-b4e881c819b79ad0)

running 11 tests
test auth_set_refuses_a_secret_in_argv ... ok
test auth_login_rejects_unsupported_provider ... ok
test auth_list_rejects_trailing_arguments ... ok
test auth_remove_of_an_unknown_key_is_reported_but_succeeds ... ok
test auth_set_validates_the_key_before_reading_a_secret ... ok
test an_empty_override_falls_back_to_the_platform_default ... ok
test auth_login_grok_device_flow_stores_oauth_tokens ... ok
test chat_prefers_an_environment_key_over_a_stored_value ... ok
test chat_uses_a_stored_provider_key ... ok
test auth_set_list_and_remove_round_trip_without_exposing_the_secret ... ok
test auth_login_grok_pkce_stores_oauth_tokens_and_powers_chat ... ok

test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.07s

     Running tests/catalog.rs (target/debug/deps/catalog-a258fc70443c930d)

running 7 tests
test a_runtime_overlay_adds_a_provider_and_model_to_models ... ok
test a_runtime_overlay_provider_routes_without_a_rebuild ... ok
test an_unknown_provider_filter_is_an_error ... ok
test a_malformed_runtime_overlay_warns_and_lists_the_embedded_catalog ... ok
test models_output_is_stable ... ok
test an_unknown_model_is_an_error ... ok
test providers_output_is_stable ... ok

test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s

     Running tests/chat.rs (target/debug/deps/chat-fb0acf2b68a50420)

running 53 tests
test an_invalid_cache_env_fails_before_a_session_is_created ... ok
test a_closed_stdout_stops_the_run ... ok
test a_legacy_session_without_a_prompt_sends_no_system_message ... ok
test a_cache_flag_overrides_the_policy_stored_on_resume ... ok
test a_legacy_session_without_a_prompt_takes_system_text_alone ... ok
test budget_discipline_honours_a_stall_env_override ... ok
test cache_defaults_to_auto_and_sends_the_openai_key ... ok
test a_resumed_session_keeps_the_recorded_cache_policy ... ok
test cache_flag_wins_over_the_environment ... ok
test cache_none_flag_strips_the_openai_key ... ok
test cache_none_from_the_environment_strips_the_openai_key ... ok
test chat_appends_system_text_to_the_default ... ok
test chat_auto_loads_project_instructions_and_preserves_them_on_resume ... ok
test chat_advertises_and_runs_the_builtin_tools ... ok
test budget_discipline_reports_a_premature_finish_with_counters ... ok
test chat_compacts_a_long_session_and_prints_one_status_line ... ok
test budget_discipline_keeps_require_changes_exit_three_for_no_changes ... ok
test budget_discipline_with_expect_tests_rejects_an_unverified_mutation ... ok
test chat_default_code_mode_plan_blocks_writes_and_allows_reads ... ok
test chat_env_no_instructions_skips_project_instructions ... ok
test chat_exits_cleanly_on_broken_stdout_pipe ... ok
test chat_code_mode_runs_by_default_and_resumes_with_a_direct_override ... ok
test chat_no_instructions_flag_skips_project_instructions ... ok
test chat_enables_sandbox_by_default_on_supported_hosts ... ok
test chat_defaults_to_code_mode_and_runs_full_workspace_script ... ok
test chat_plan_mode_advertises_plan_tools_and_blocks_writes ... ok
test chat_no_sandbox_flag_disables_default_sandbox ... ok
test chat_sends_and_records_the_default_prompt ... ok
test chat_sends_a_viewed_image_in_a_follow_up_user_message ... ok
test chat_keeps_the_bash_directory_between_tool_calls ... ok
test chat_subagents_runs_child_streams_progress_and_persists_logs ... ok
test chat_prints_paid_summary_usage_when_the_run_fails ... ok
test chat_test_loop_injects_one_verification_prompt ... ok
test chat_plan_mode_runs_bash_in_read_only_sandbox ... ok
test chat_rejects_plan_combined_with_require_changes ... ok
test chat_with_keel_hooks_env_runs_workspace_hooks ... ok
test chat_with_hooks_flag_runs_workspace_hooks ... ok
test chat_without_hooks_still_reports_parse_warnings ... ok
test interactive_chat_toggles_plan_mode_with_slash_plan ... ok
test chat_verify_message_does_not_call_an_unparsed_failure_zero_failures ... ok
test chat_without_hooks_does_not_run_workspace_hooks ... ok
test resumed_chat_advertises_the_builtin_tools ... ok
test resumed_chat_appends_system_text_to_the_recorded_prompt ... ok
test require_changes_does_not_mask_a_failed_turn ... ok
test resumed_chat_keeps_the_recorded_prompt_without_the_default ... ok
test require_changes_needs_a_one_shot_prompt ... ok
test require_changes_fails_a_run_that_leaves_the_workspace_clean ... ok
test resumed_chat_starts_bash_in_the_recorded_directory ... ok
test require_changes_passes_when_the_run_writes_a_file ... ok
test tool_mode_env_and_flag_precedence_and_invalid_env_validation ... ok
test chat_with_jobs_runs_a_background_job_through_the_harness ... ok
test chat_verify_message_keeps_the_parsed_failure_count ... ok
test a_stalled_provider_stream_reports_a_timeout_instead_of_hanging ... ok

test result: ok. 53 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.12s

     Running tests/route.rs (target/debug/deps/route-75123db9003e76e0)

running 2 tests
test route_prints_the_catalog_window_and_output_limit ... ok
test route_shows_configured_mcp_servers ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s

     Running tests/tools.rs (target/debug/deps/tools-204512c592c54616)

running 10 tests
test tools_with_mcp_reports_a_broken_server ... ok
test tools_with_plan_lists_plan_mode_tools ... ok
test keel_mcp_env_is_the_scripted_opt_in ... ok
test tools_with_mcp_lists_fixture_tools ... ok
test tools_lists_web_tools_only_when_opted_in ... ok
test tools_without_mcp_does_not_start_configured_servers ... ok
test tools_lists_the_eight_builtins_and_jobs_only_when_opted_in ... ok
test tools_without_mcp_reports_config_warnings ... ok
test tools_lists_agent_only_when_subagents_opted_in ... ok
test tools_without_mcp_does_not_contact_http_servers ... ok

test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.23s

➜  keel-harness git:(m13-plan-mode) ✗ cargo test -p keel-core --tests && cargo test -p keel-cli --tests
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.41s
     Running unittests src/lib.rs (target/debug/deps/keel_core-4de479cc0d96aadf)

running 117 tests
test assemble::tests::deltas_are_overridden_by_authoritative_end_events ... ok
test assemble::tests::an_error_keeps_partial_content ... ok
test assemble::tests::tool_arguments_are_authoritative_at_the_end ... ok
test budget::tests::the_benchmark_preset_enables_every_rule_and_plain_chat_does_not ... ok
test budget::tests::an_empty_failed_set_is_not_treated_as_a_shrink ... ok
test budget::tests::the_reserve_prompt_waits_below_the_reserve_and_needs_no_mutation ... ok
test assemble::tests::provenance_is_attached_to_model_parts_only ... ok
test budget::tests::a_repeat_stall_counts_identical_calls_and_resets_after_a_mutation ... ok
test budget::tests::a_workspace_scan_sees_a_new_file ... ok
test budget::tests::unshrunk_failures_reset_on_a_strict_subset_or_a_pass ... ok
test budget::tests::environment_values_override_the_baseline_and_bad_values_fail ... ok
test builder::tests::unimplemented_protocols_fail_with_a_typed_error ... ok
test builder::tests::builds_a_chat_route_for_a_gateway_model ... ok
test builder::tests::provider_notes_do_not_leak_into_route_selection ... ok
test builder::tests::builds_an_anthropic_route_end_to_end ... ok
test builder::tests::builds_a_responses_route_for_an_openai_reasoning_model ... ok
test builder::tests::catalog_credentials_name_a_store_key ... ok
test code_mode::tests::includes_builtin_contracts_only_for_in_scope_tools ... ok
test builder::tests::builds_openai_codex_route_and_rejects_chat_models ... ok
test code_mode::tests::omits_script_tools_when_only_documented_builtins_are_in_scope ... ok
test compact::tests::a_small_window_keeps_the_newest_messages_that_fit ... ok
test compact::tests::a_tool_result_never_crosses_the_cut_without_its_call ... ok
test compact::tests::only_plain_user_messages_are_kept_verbatim ... ok
test compact::tests::the_summary_budget_uses_the_room_left_in_the_window ... ok
test compact::tests::the_summary_message_always_starts_with_the_handoff_prefix ... ok
test code_mode::tests::catalog_lookup_supports_batch_names_and_auto_additional_schemas ... ok
test compact::tests::the_user_budget_is_capped_by_the_window_fraction_and_the_codex_limit ... ok
test compact::tests::the_view_keeps_recent_user_messages_in_order_then_the_summary ... ok
test hooks::tests::an_exit_zero_json_deny_blocks_and_names_the_decision ... ok
test compact::tests::the_newest_user_message_is_kept_even_over_the_budget ... ok
test hooks::tests::bash_matchers_from_both_harnesses_match_the_keel_tool ... ok
test hooks::tests::settings_and_hooks_json_contribute_command_hooks ... ok
test instructions::tests::deduplicates_symlinked_instruction_files ... ok
test instructions::tests::empty_workspace_loads_nothing ... ok
test instructions::tests::ignores_directories_named_like_instruction_files ... ok
test hooks::tests::a_top_level_codex_event_and_a_bad_file_are_handled ... ok
test instructions::tests::enforces_total_byte_cap_and_warns_cleanly ... ok
test instructions::tests::skips_empty_and_whitespace_only_files ... ok
test instructions::tests::skips_invalid_utf8_with_warning ... ok
test instructions::tests::truncates_multibyte_utf8_on_char_boundary ... ok
test prompt::tests::a_legacy_session_without_a_recorded_prompt_takes_appended_text_alone ... ok
test prompt::tests::a_stored_prompt_is_used_as_is ... ok
test prompt::tests::appended_text_after_a_stored_prompt_does_not_add_the_default ... ok
test prompt::tests::appended_text_follows_the_default_after_a_clear_separator ... ok
test prompt::tests::default_working_rules_omit_opening_identity_and_keep_grounding_rules ... ok
test prompt::tests::plan_mode_prompt_matches_bash_availability ... ok
test prompt::tests::the_default_prompt_names_keel_and_the_agent_role ... ok
test run::tests::code_call_summary_prefers_non_empty_label_over_default ... ok
test instructions::tests::without_git_root_only_scans_workspace_directory ... ok
test skills::tests::a_missing_name_uses_the_directory_and_a_missing_description_uses_the_body ... ok
test skills::tests::a_skill_file_yields_name_description_and_body ... ok
test skills::tests::a_folded_description_and_when_to_use_join_the_listing_text ... ok
test instructions::tests::loads_global_repo_workspace_and_local_in_specificity_order ... ok
test store::tests::a_cache_policy_round_trips_in_the_header ... ok
test store::tests::a_bash_cwd_record_is_auxiliary_and_the_newest_one_wins ... ok
test store::tests::a_compaction_record_replaces_the_view_and_later_messages_append ... ok
test store::tests::a_compaction_record_round_trips_working_memory_and_its_counters ... ok
test store::tests::a_half_written_last_line_is_dropped ... ok
test store::tests::a_log_without_a_bash_cwd_record_starts_with_no_directory ... ok
test store::tests::a_log_round_trips_its_header_and_messages ... ok
test skills::tests::discovery_reads_workspace_and_user_dirs_and_the_project_wins ... ok
test store::tests::a_newer_log_version_is_refused ... ok
test store::tests::a_version_1_log_still_loads ... ok
test store::tests::a_test_status_record_is_auxiliary_and_leaves_history_unchanged ... ok
test store::tests::a_version_2_compaction_record_still_loads_without_working_memory ... ok
test store::tests::an_empty_directory_has_no_latest_session ... ok
test store::tests::a_version_3_log_starts_without_a_bash_directory ... ok
test store::tests::corruption_before_the_last_line_is_reported ... ok
test store::tests::create_refuses_a_symlink_at_the_log_path ... ok
test store::tests::open_and_read_refuse_a_symlink_log ... ok
test store::tests::list_orders_sessions_and_latest_picks_the_newest ... ok
test store::tests::create_sets_0700_dir_and_0600_file_modes ... ok
test store::tests::the_project_directory_is_stable_and_separates_projects ... ok
test store::tests::timestamps_render_utc ... ok
test store::tests::symlinked_session_directory_is_followed_and_not_chmodded ... ok
test store::tests::the_latest_compaction_record_wins ... ok
test subagent::catalog::tests::builtins_include_four_standard_roles ... ok
test subagent::catalog::tests::listing_in_plan_mode_omits_write_agents ... ok
test subagent::sources::tests::evidence_is_bounded_deduplicated_and_contains_no_file_contents ... ok
test subagent::catalog::tests::parses_claude_markdown_and_codex_toml_with_precedence ... ok
test test_loop::tests::a_failure_with_parsed_names_keeps_the_existing_verification_wording ... ok
test test_loop::tests::a_failure_without_a_known_shape_still_records_the_output_tail ... ok
test test_loop::tests::a_failure_without_parsed_names_is_not_reported_as_zero_failures ... ok
test test_loop::tests::a_passing_run_clears_the_failure_details ... ok
test test_loop::tests::cargo_failure_keeps_the_failing_test_name ... ok
test test_loop::tests::django_runtests_commands_are_recognised ... ok
test test_loop::tests::django_runtests_failures_keep_the_unittest_names ... ok
test test_loop::tests::ordinary_commands_are_not_test_commands ... ok
test test_loop::tests::pytest_failure_keeps_the_name_and_an_assertion_excerpt ... ok
test test_loop::tests::test_commands_are_recognised_through_wrappers ... ok
test test_loop::tests::the_command_argument_is_the_only_source ... ok
test test_loop::tests::the_verification_prompt_asks_for_the_missing_test ... ok
test test_loop::tests::unittest_failures_are_named ... ok
test test_loop::tests::working_memory_names_the_latest_failure ... ok
test tokens::tests::a_message_carries_a_fixed_overhead ... ok
test tokens::tests::an_image_is_charged_flat_not_by_its_base64_length ... ok
test tokens::tests::content_kind_does_not_change_the_text_rate ... ok
test tokens::tests::empty_text_costs_nothing ... ok
test tokens::tests::estimates_grow_with_content ... ok
test tokens::tests::the_request_estimate_adds_system_and_tools ... ok
test tokens::tests::the_text_rate_is_one_token_per_three_bytes_rounded_up ... ok
test tokens::tests::tool_calls_and_results_include_ids_and_payloads ... ok
test working_memory::tests::a_leading_json_object_splits_at_the_end_of_the_value ... ok
test working_memory::tests::a_malformed_or_missing_block_falls_back_to_the_whole_response ... ok
test working_memory::tests::a_second_merge_keeps_a_fact_recorded_before_the_first ... ok
test working_memory::tests::bash_commands_keep_their_exit_status_and_first_output_line ... ok
test subagent::worktree::tests::non_git_directory_returns_actionable_error ... ok
test working_memory::tests::successful_writes_and_edits_are_deduplicated_ordered_and_capped ... ok
test working_memory::tests::every_narrative_field_is_capped ... ok
test working_memory::tests::the_rendered_block_is_stable ... ok
test working_memory::tests::the_size_limit_drops_oldest_commands_then_oldest_files ... ok
test code_mode::tests::handles_undefined_properties_without_panicking ... ok
test code_mode::tests::blocks_eval_and_function_constructor ... ok
test code_mode::tests::accepts_top_level_await_and_surfaces_rejected_errors ... ok
test code_mode::tests::evaluates_expression_return_and_console_output ... ok
test code_mode::tests::enforces_loop_limit_even_inside_try_catch ... ok
test subagent::worktree::tests::clean_worktree_is_removed_and_dirty_worktree_is_retained ... ok

test result: ok. 117 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.26s

     Running tests/budget.rs (target/debug/deps/budget-6593e8bc8d8c935d)

running 16 tests
test a_task_deadline_stops_at_the_next_turn_boundary ... ok
test a_failure_or_cancellation_is_never_relabelled_premature ... ok
test an_end_turn_without_a_mutation_is_premature ... ok
test a_sympy_shaped_run_stalls_before_the_cap_and_names_the_signal ... ok
test every_stop_path_has_a_distinct_label_and_a_harness_cut_is_not_end_turn ... ok
test plain_chat_emits_no_progress_event_and_has_no_guard ... ok
test a_repeated_call_stall_fires_at_k_and_not_one_below ... ok
test a_no_progress_stall_fires_at_the_threshold_and_not_one_turn_below ... ok
test a_mutation_without_a_visible_test_is_premature_only_when_tests_are_expected ... ok
test a_workspace_change_from_bash_counts_even_without_a_mutation_tool ... ok
test progress_is_one_event_per_turn_with_per_phase_counters ... ok
test the_soft_budget_message_is_never_sent_after_a_mutation ... ok
test the_soft_budget_message_appears_once_at_the_reserve_boundary ... ok
test a_sphinx_shaped_first_empty_attempt_does_not_block_the_retry ... ok
test a_converging_run_that_mutates_early_and_investigates_is_not_stopped ... ok
test an_unshrunk_test_failure_stall_fires_at_m_and_not_one_below ... ok

test result: ok. 16 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s

     Running tests/compaction.rs (target/debug/deps/compaction-9542e0a624f5f2d0)

running 26 tests
test a_resumed_session_carries_its_working_memory_on_the_first_request ... ok
test a_malformed_structured_block_falls_back_without_losing_observed_facts ... ok
test a_compacted_view_that_exactly_fills_the_window_is_rejected ... ok
test a_compacted_view_that_cannot_fit_fails_clearly ... ok
test a_session_that_never_compacted_sends_no_working_memory ... ok
test a_mid_stream_overflow_keeps_the_newest_user_message_over_budget ... ok
test a_context_overflow_compacts_once_and_retries ... ok
test a_mid_stream_context_overflow_compacts_and_retries ... ok
test a_summary_request_that_cannot_fit_fails_without_sending ... ok
test a_second_context_overflow_is_a_normal_failure ... ok
test a_truncated_summary_fails_clearly ... ok
test a_second_mid_stream_overflow_is_a_normal_failure ... ok
test a_view_fit_failure_names_a_pending_input_that_does_not_fit ... ok
test kept_user_messages_stay_strictly_under_the_budget ... ok
test a_view_fit_failure_names_the_output_budget_when_it_alone_is_too_large ... ok
test a_small_catalog_entry_drives_the_trigger ... ok
test an_available_user_message_budget_boundary_still_compacts ... ok
test an_anthropic_compaction_summary_never_carries_cache_fields ... ok
test a_threshold_then_overflow_compaction_reports_both ... ok
test compaction_happens_at_the_trigger_boundary_and_not_before ... ok
test the_compacted_view_drops_calls_and_results_together ... ok
test summary_usage_does_not_inflate_the_next_trigger ... ok
test the_summary_request_uses_the_session_route_and_offers_no_tools ... ok
test two_compactions_keep_a_fact_recorded_before_the_first ... ok
test resuming_a_compacted_session_sends_the_same_request ... ok
test a_long_session_keeps_going_past_the_window ... ok

test result: ok. 26 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s

     Running tests/plan_mode.rs (target/debug/deps/plan_mode-d3769d577e9b019c)

running 8 tests
test plan_mode_omits_bash_guidance_when_bash_is_not_advertised ... ok
test plan_mode_advertises_read_only_tools_plus_bash_and_injects_prompt ... ok
test plan_mode_blocks_mutating_tools_without_asking_for_permission ... ok
test plan_mode_allows_reads_and_blocks_file_edits_even_with_allow_all ... ok
test plan_mode_prompt_override_replaces_default_and_cleans_up_on_toggle ... ok
test plan_mode_toggles_off_and_back_on_between_turns ... ok
test plan_mode_bash_still_checks_permissions ... ok
test plan_mode_bash_runs_in_read_only_sandbox_and_blocks_workspace_writes ... ok

test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s

     Running tests/run.rs (target/debug/deps/run-42dc9d7765ffc0b9)

running 39 tests
test a_cancelled_harness_never_calls_the_model ... ok
test a_decode_failure_is_not_retried ... ok
test a_harness_advertises_its_registry_tools ... ok
test a_session_cache_policy_reaches_the_wire_request ... ok
test a_compaction_emits_one_status_event ... ok
test a_session_object_policy_places_exact_anthropic_pointers ... ok
test a_retryable_failure_replays_the_turn_without_duplicating_input ... ok
test a_denied_tool_returns_an_error_result_without_running ... ok
test a_non_empty_session_tool_list_is_kept ... ok
test a_text_only_target_gets_the_placeholder_instead_of_the_image ... ok
test a_compacted_tool_turn_leaves_no_orphan_result ... ok
test an_image_outcome_is_sent_in_a_follow_up_user_message ... ok
test an_unknown_tool_returns_an_error_result ... ok
test a_session_log_holds_tool_results_in_order ... ok
test a_tracked_test_failure_survives_compaction ... ok
test cancellation_mid_stream_stops_reading_the_stream ... ok
test code_mode_accepts_optional_labels_and_keeps_native_ui_tools ... ok
test a_timed_out_tool_returns_an_error_result_and_the_loop_continues ... ok
test code_mode_bounds_loops_and_child_calls_and_returns_errors ... ok
test an_idle_timeout_after_partial_output_replays_at_the_turn_boundary ... ok
test code_mode_cancellation_closes_the_script_turn ... ok
test cancellation_during_a_tool_leaves_a_complete_transcript ... ok
test cancellation_during_backoff_stops_the_run ... ok
test cancellation_inside_a_parallel_batch_leaves_one_result_per_call ... ok
test executes_a_tool_and_replays_its_output ... ok
test code_mode_enforces_scope_and_checks_permissions_per_child ... ok
test parallel_safe_tools_run_concurrently_and_keep_call_order ... ok
test retries_stop_at_max_attempts ... ok
test code_mode_uses_native_results_on_responses_and_anthropic ... ok
test the_pre_final_reminder_is_opt_in ... ok
test the_pre_final_reminder_fires_once_and_does_not_loop ... ok
test the_turn_budget_stops_a_model_that_keeps_calling_tools ... ok
test code_mode_composes_real_tools_and_only_replays_the_script_result ... ok
test two_view_image_calls_in_one_batch_produce_two_messages_in_call_order ... ok
test parallel_batches_larger_than_eight_keep_order_across_chunks ... ok
test code_mode_tracks_mutations_tests_and_compaction_facts_across_resume ... ok
test cancellation_before_a_parallel_batch_matches_the_sequential_loop ... ok
test parallel_results_match_a_sequential_run ... ok
test an_unsafe_call_is_a_barrier_between_safe_calls ... ok

test result: ok. 39 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.37s

     Running tests/session.rs (target/debug/deps/session-7161078545b66d68)

running 12 tests
test a_mid_stream_failure_keeps_partial_output ... ok
test a_legacy_session_without_a_recorded_prompt_sends_no_system_message ... ok
test a_sink_sees_every_message_that_enters_history ... ok
test a_session_without_host_text_carries_the_default_prompt ... ok
test a_resumed_prompt_is_kept_without_the_default ... ok
test a_legacy_session_without_a_recorded_prompt_takes_appended_text_alone ... ok
test pre_stream_failures_leave_history_untouched ... ok
test connection_failures_do_not_commit_user_input ... ok
test a_tool_loop_replays_a_synthesized_result ... ok
test appended_host_text_follows_the_default_prompt ... ok
test appending_to_a_resumed_prompt_does_not_add_the_default ... ok
test a_session_log_holds_the_transcript_of_a_turn ... ok

test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s

     Running tests/skills_hooks.rs (target/debug/deps/skills_hooks-4d8b0ac556f9800d)

running 3 tests
test a_skill_is_listed_in_the_prompt_and_loading_returns_its_body ... ok
test a_pre_tool_hook_that_exits_nonzero_blocks_the_tool_and_names_the_hook ... ok
test a_pre_tool_hook_that_exits_zero_allows_bash ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.07s

     Running tests/subagents.rs (target/debug/deps/subagents-b3d9bb05f8ba7fbd)

running 12 tests
test custom_agent_cannot_escalate_beyond_parent_tools ... ok
test plan_mode_allows_read_only_subagent_and_refuses_write_subagent ... ok
test parallel_subagents_preserve_call_order ... ok
test explore_subagent_isolates_context_rolls_up_usage_and_emits_live_events ... ok
test max_depth_two_allows_grandchild_and_blocks_depth_three ... ok
test subagent_config_excluded_tools_strips_tools_from_children ... ok
test resume_continues_prior_subagent_history_and_persists_session_logs ... ok
test subagent_start_hook_can_block_and_inject_context ... ok
test unknown_model_override_returns_actionable_error ... ok
test capped_explore_hands_source_locations_back_to_parent ... ok
test cancellation_propagates_to_running_subagent ... ok
test worktree_isolation_keeps_dirty_branch_and_cleans_empty_worktree ... ok

test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.26s

     Running tests/test_loop.rs (target/debug/deps/test_loop-c5b24cbfb8d7e32d)

running 3 tests
test end_turn_on_max_turns_does_not_inject_verify_prompt_or_report_max_turns ... ok
test a_failing_command_that_is_not_a_test_run_does_not_become_a_test_status ... ok
test a_bug_fix_that_runs_the_test_passes_and_records_both_runs ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.16s

    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.10s
     Running unittests src/main.rs (target/debug/deps/keel-b5c5c592aa0ccd72)

running 18 tests
test indicator::tests::enabled_requires_a_terminal_and_no_mcp_debug_lines ... ok
test indicator::tests::disabled_state_never_paints ... ok
test indicator::tests::end_text_line_skips_the_newline_only_after_a_fresh_line ... ok
test indicator::tests::a_partial_line_is_not_overwritten ... ok
test indicator::tests::a_redirected_stdout_does_not_mark_a_terminal_line ... ok
test indicator::tests::finish_clears_and_stays_silent ... ok
test indicator::tests::activity_restarts_the_quiet_window ... ok
test indicator::tests::frames_cycle_in_order ... ok
test indicator::tests::suspend_clears_and_resume_restarts_the_window ... ok
test indicator::tests::a_new_attempt_resets_the_retry_label_and_elapsed ... ok
test indicator::tests::a_parallel_batch_stays_on_a_tool_until_the_last_result ... ok
test indicator::tests::stays_silent_until_the_threshold ... ok
test indicator::tests::begin_turn_resets_the_previous_phase_and_line_state ... ok
test indicator::tests::long_tool_names_are_clamped ... ok
test indicator::tests::label_follows_the_phase ... ok
test indicator::tests::subagent_phase_tracks_active_subagents_and_restores_previous_phase ... ok
test tests::resolve_cli_route_rejects_openai_oauth_for_non_openai_or_chat_models ... ok
test tests::resolve_cli_route_auto_selects_openai_oauth_for_luna_when_no_api_key ... ok

test result: ok. 18 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s

     Running tests/auth.rs (target/debug/deps/auth-b4e881c819b79ad0)

running 11 tests
test auth_list_rejects_trailing_arguments ... ok
test auth_login_rejects_unsupported_provider ... ok
test auth_set_refuses_a_secret_in_argv ... ok
test auth_remove_of_an_unknown_key_is_reported_but_succeeds ... ok
test auth_set_validates_the_key_before_reading_a_secret ... ok
test an_empty_override_falls_back_to_the_platform_default ... ok
test auth_login_grok_device_flow_stores_oauth_tokens ... ok
test chat_uses_a_stored_provider_key ... ok
test chat_prefers_an_environment_key_over_a_stored_value ... ok
test auth_set_list_and_remove_round_trip_without_exposing_the_secret ... ok
test auth_login_grok_pkce_stores_oauth_tokens_and_powers_chat ... ok

test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.82s

     Running tests/catalog.rs (target/debug/deps/catalog-a258fc70443c930d)

running 7 tests
test a_malformed_runtime_overlay_warns_and_lists_the_embedded_catalog ... ok
test models_output_is_stable ... ok
test a_runtime_overlay_provider_routes_without_a_rebuild ... ok
test an_unknown_provider_filter_is_an_error ... ok
test a_runtime_overlay_adds_a_provider_and_model_to_models ... ok
test an_unknown_model_is_an_error ... ok
test providers_output_is_stable ... ok

test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

     Running tests/chat.rs (target/debug/deps/chat-fb0acf2b68a50420)

running 53 tests
test an_invalid_cache_env_fails_before_a_session_is_created ... ok
test a_legacy_session_without_a_prompt_sends_no_system_message ... ok
test a_closed_stdout_stops_the_run ... ok
test a_cache_flag_overrides_the_policy_stored_on_resume ... ok
test a_legacy_session_without_a_prompt_takes_system_text_alone ... ok
test budget_discipline_honours_a_stall_env_override ... ok
test a_resumed_session_keeps_the_recorded_cache_policy ... ok
test cache_defaults_to_auto_and_sends_the_openai_key ... ok
test cache_flag_wins_over_the_environment ... ok
test cache_none_flag_strips_the_openai_key ... ok
test cache_none_from_the_environment_strips_the_openai_key ... ok
test chat_appends_system_text_to_the_default ... ok
test chat_advertises_and_runs_the_builtin_tools ... ok
test chat_auto_loads_project_instructions_and_preserves_them_on_resume ... ok
test chat_compacts_a_long_session_and_prints_one_status_line ... ok
test chat_default_code_mode_plan_blocks_writes_and_allows_reads ... ok
test chat_code_mode_runs_by_default_and_resumes_with_a_direct_override ... ok
test budget_discipline_keeps_require_changes_exit_three_for_no_changes ... ok
test budget_discipline_with_expect_tests_rejects_an_unverified_mutation ... ok
test chat_env_no_instructions_skips_project_instructions ... ok
test chat_defaults_to_code_mode_and_runs_full_workspace_script ... ok
test chat_exits_cleanly_on_broken_stdout_pipe ... ok
test budget_discipline_reports_a_premature_finish_with_counters ... ok
test chat_no_instructions_flag_skips_project_instructions ... ok
test chat_enables_sandbox_by_default_on_supported_hosts ... ok
test chat_no_sandbox_flag_disables_default_sandbox ... ok
test chat_plan_mode_advertises_plan_tools_and_blocks_writes ... ok
test chat_sends_a_viewed_image_in_a_follow_up_user_message ... ok
test chat_sends_and_records_the_default_prompt ... ok
test chat_keeps_the_bash_directory_between_tool_calls ... ok
test chat_prints_paid_summary_usage_when_the_run_fails ... ok
test chat_subagents_runs_child_streams_progress_and_persists_logs ... ok
test chat_test_loop_injects_one_verification_prompt ... ok
test chat_plan_mode_runs_bash_in_read_only_sandbox ... ok
test chat_with_hooks_flag_runs_workspace_hooks ... ok
test chat_rejects_plan_combined_with_require_changes ... ok
test chat_with_keel_hooks_env_runs_workspace_hooks ... ok
test chat_without_hooks_still_reports_parse_warnings ... ok
test interactive_chat_toggles_plan_mode_with_slash_plan ... ok
test chat_without_hooks_does_not_run_workspace_hooks ... ok
test chat_verify_message_does_not_call_an_unparsed_failure_zero_failures ... ok
test chat_verify_message_keeps_the_parsed_failure_count ... ok
test resumed_chat_appends_system_text_to_the_recorded_prompt ... ok
test resumed_chat_advertises_the_builtin_tools ... ok
test resumed_chat_keeps_the_recorded_prompt_without_the_default ... ok
test resumed_chat_starts_bash_in_the_recorded_directory ... ok
test require_changes_needs_a_one_shot_prompt ... ok
test tool_mode_env_and_flag_precedence_and_invalid_env_validation ... ok
test require_changes_does_not_mask_a_failed_turn ... ok
test require_changes_fails_a_run_that_leaves_the_workspace_clean ... ok
test require_changes_passes_when_the_run_writes_a_file ... ok
test chat_with_jobs_runs_a_background_job_through_the_harness ... ok
test a_stalled_provider_stream_reports_a_timeout_instead_of_hanging ... ok

test result: ok. 53 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.04s

     Running tests/route.rs (target/debug/deps/route-75123db9003e76e0)

running 2 tests
test route_prints_the_catalog_window_and_output_limit ... ok
test route_shows_configured_mcp_servers ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s

     Running tests/tools.rs (target/debug/deps/tools-204512c592c54616)

running 10 tests
test tools_with_mcp_reports_a_broken_server ... ok
test tools_with_plan_lists_plan_mode_tools ... ok
test keel_mcp_env_is_the_scripted_opt_in ... ok
test tools_with_mcp_lists_fixture_tools ... ok
test tools_without_mcp_does_not_start_configured_servers ... ok
test tools_lists_web_tools_only_when_opted_in ... ok
test tools_lists_agent_only_when_subagents_opted_in ... ok
test tools_without_mcp_reports_config_warnings ... ok
test tools_lists_the_eight_builtins_and_jobs_only_when_opted_in ... ok
test tools_without_mcp_does_not_contact_http_servers ... ok

test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.22s

➜  keel-harness git:(m13-plan-mode) ✗ python3 -c '
p = "/Users/kevinananda/.gemini/antigravity/brain/acabcdb7-921d-475e-bc79-c8a0803dd142/scratch/keel-live-probe/evaluator.py"
s = open(p).read().replace("item.score >= min_score and item.error_rate_pct <= max_error_pct", "item.score > min_score and item.error_rate_pct < max_error_pct")
open(p, "w").write(s)
'
➜  keel-harness git:(m13-plan-mode) ✗ KEEL_CREDENTIALS="$HOME/Library/Application Support/Keel/harnesses/keel/agent/credentials.json" \
KEEL_CATALOG="/Users/kevinananda/Codes/keel-harness/crates/keel-evals/tests/fixtures/lookup-luna.toml" \
./target/debug/keel chat openai/gpt-6-luna \
  --openai-oauth \
  --workspace "/Users/kevinananda/.gemini/antigravity/brain/acabcdb7-921d-475e-bc79-c8a0803dd142/scratch/keel-live-probe" \
  --no-instructions \
  --test-loop \
  --budget-discipline \
  --expect-tests \
  --max-turns 12 \
  --yes \
  --prompt "Using config.json and rules.csv, parse the threshold rules for target_env in JS, fix the threshold bug in evaluator.py using apply_patch (or edit if needed), and run python3 -m unittest until all tests pass. Report the parsed rules as JSON and summarize what changed."
keel: session 1796205075-c5a3 (resume with `keel chat --resume 1796205075-c5a3`)
[tool] script: Locating rule and test files
[tool] glob: glob **/*
[glob ok] result retained inside script
[script ok] __pycache__/evaluator.cpython-311.pyc __pycache__/test_evaluator.cpython-311.pyc config.json evaluator.py rules.csv test_evaluator.py
[tool] script: Reading evaluator inputs and tests
[tool] read: read config.json
[tool] read: read rules.csv
[tool] read: read evaluator.py
[tool] read: read test_evaluator.py
[read ok] result retained inside script
[read ok] result retained inside script
[read ok] result retained inside script
[read ok] result retained inside script
[script ok] ---0---      1→{      2→  "target_env": "prod",      3→  "min_score": 80,      4→  "rules_file": "rules.csv"      5→} ---1---      1→env,rule  [... 2756 bytes truncated ...]  0, 5.1), 80, 5.0))     14→     15→     16→if __name__ == "__main__":     17→    unittest.main()
[tool] script: Parsing rules and checking tests
[tool] bash: bash: python3 - <<'PY'
[bash error] result retained inside script
[script ok] exit: 1 stdout: {   "target_env": "prod",   "rules": [     {       "rule": "error_rate_pct",       "threshold": 5     },     {       "rule": "min_score",  [... 701 bytes truncated ...]  LED (failures=1) If this exit was not expected, read stderr and fix the command or the code, then retry
[tool] script: Fixing threshold inclusivity
[tool] edit: edit evaluator.py
[edit ok] result retained inside script
[script ok] replaced 1 occurrence(s) in evaluator.py
[tool] script: Verifying evaluator tests
[tool] bash: bash: python3 -m unittest
[bash ok] result retained inside script
[script ok] exit: 0 stderr: ... ---------------------------------------------------------------------- Ran 3 tests in 0.000s  OK
Parsed rules for `target_env: "prod"`:

```json
[
  {
    "rule": "error_rate_pct",
    "threshold": 5
  },
  {
    "rule": "min_score",
    "threshold": 80
  }
]
```

Updated `evaluate_release` in `evaluator.py` so values exactly at the minimum score and maximum error thresholds pass (`>=` and `<=` instead of strict comparisons).

Verified with `python3 -m unittest`: all 3 tests pass.
[verify] asking for the final summary (visible tests ran; 0 failing test(s))
**Changed:** Updated `evaluate_release` in `evaluator.py` to accept values exactly at the configured thresholds: score `>= min_score` and error rate `<= max_error_pct`. No tests were changed or deleted.

**Ran:** Parsed the `prod` rules from `config.json` and `rules.csv`, then ran `python3 -m unittest`. All 3 tests passed.

**Still unverified:** No checks beyond the provided unit tests and rule parsing were run.
[end] turns 7 in 46560 out 669 cache read 5376 write 0
[budget] mutations=1 workspace_changes=1 test_runs=2 test_improvements=1 new_information=8 idle_turns=2 repeated_calls=0 soft_budget_prompts=0 verify_prompts=1 phase=implementing exploring_turns=3 implementing_turns=4
keel: session log /Users/kevinananda/Library/Application Support/keel/sessions/d-475e-bc79-c8a0803dd142-scratch-keel-live-probe-7b2f4/1796205075-c5a3.jsonl
[tests] 2 visible test run(s); last passed
➜  keel-harness git:(m13-plan-mode) ✗
