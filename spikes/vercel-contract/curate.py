#!/usr/bin/env python3
"""Copy the sanitized exchanges that the backend's tests need into the fixtures directory.

    curate.py <fixtures dir>

Reads $VC_OUT/clean. Refuses to write a fixture that still matches a secret pattern, or that
contains one of the real values when the credentials are in the environment.
"""

import json
import os
import re
import sys

OUT = os.environ.get("VC_OUT", os.path.join(os.path.dirname(os.path.abspath(__file__)), "out"))
DEST = sys.argv[1]
FORBIDDEN = re.compile(r"team_|prj_|Bearer|vercel\.run|sbx_(?!doesnotexist)[A-Za-z0-9]{8}|@[a-z0-9-]+\.[a-z]{2,}")

# capture name -> fixture name
FIXTURES = {
    # create
    "create-v2": "create_v2_deny_all",
    "create-v3-image-custom-policy": "create_v3_image_custom_policy",
    "create-v3-no-image": "create_v3_no_image",
    "err-create-v2-empty-body": "create_v2_err_400_missing_project",
    "err-create-v3-empty-body": "create_v3_err_400_missing_project",
    "err-400-create-v2-invalid": "create_v2_err_400_unknown_field",
    "err-400-create-v3-invalid": "create_v3_err_400_unknown_field",
    "err-400-create-timeout-too-small": "create_err_400_timeout_too_small",
    "err-400-create-vcpus-odd": "create_err_400_vcpus_odd",
    "err-400-create-tags-as-list": "create_err_400_tags_not_object",
    "err-create-timeout-over-plan": "create_err_400_timeout_over_plan",
    "err-create-name-taken": "create_err_400_name_taken",
    "err-create-v2-image-missing": "create_v2_err_404_image_not_found",
    "err-create-v3-image-missing": "create_v3_err_404_image_not_found",
    # auth and not found
    "err-403-invalid-token": "auth_err_403_invalid_token",
    "err-403-missing-token": "auth_err_403_missing_token",
    "err-404-session": "session_get_err_404",
    "err-404-sandbox-name": "sandbox_get_err_404",
    "err-404-delete-name": "delete_err_404",
    "err-404-stop-session": "stop_err_415_no_content_type",
    # status and listing
    "session-get-running": "session_get_running",
    "sandbox-get-by-name": "sandbox_get_running",
    "list-by-prefix": "list_by_name_prefix",
    "list-by-tag": "list_by_tag",
    "err-400-list-prefix-without-sort": "list_err_400_prefix_without_sort",
    "list-page-1": "list_page_1",
    "list-page-2": "list_page_2_last",
    # files
    "fs-mkdir": "fs_mkdir",
    "fs-write": "fs_write",
    "fs-write-64mib": "fs_write_64mib",
    "err-400-fs-write-cwd-missing": "fs_write_err_400_cwd_missing",
    "fs-write-dotdot-entry": "fs_write_err_400_dotdot_entry",
    "fs-write-not-gzip": "fs_write_err_400_not_gzip",
    # commands
    "cmd-wait-identity": "cmd_wait_logs_exit_3",
    "cmd-wait-sudo": "cmd_wait_sudo",
    "cmd-start-detached": "cmd_start_detached",
    "cmd-get": "cmd_get_running",
    "cmd-get-wait": "cmd_get_wait_finished",
    "cmd-logs": "cmd_logs",
    "err-cmd-not-found-binary": "cmd_err_400_command_failed",
    "err-404-cmd": "cmd_get_err_404",
    "sudo-true-without-binary": "cmd_sudo_err_400_no_sudo_binary",
    "err-cmd-on-stopped": "cmd_err_410_sandbox_stopped",
    # network policy on a running session
    "policy-allow-all": "policy_allow_all",
    "policy-deny-all": "policy_deny_all",
    "policy-allow-all-with-denied-cidrs-legacy": "policy_err_400_allow_all_with_denied_cidrs",
    "policy-allow-star-with-subnets-deny": "policy_allow_star_deny_cidrs",
    "policy-subnets-deny-only": "policy_deny_cidrs_only_blocks_all",
    "policy-custom-legacy-denied-cidrs": "policy_legacy_custom_form",
    "policy-allow-domains": "policy_allow_domains",
    "policy-empty-object": "policy_empty_object_blocks_all",
    # timeout, stop, delete
    "extend-timeout": "extend_timeout",
    "err-extend-timeout-over-plan": "extend_timeout_err_400_over_plan",
    "stop": "stop",
    "stop-again": "stop_already_stopped",
    "session-get-stopped": "session_get_stopped_requested",
    "sandbox-get-by-name-stopped": "sandbox_get_stopped",
    "list-after-stop": "list_stopped_still_listed",
    "delete": "delete",
    "delete-while-running": "delete_while_running",
    "session-get-after-delete-while-running": "session_get_after_delete_while_running_err_404",
    "list-after-delete": "list_after_delete_empty",
    "session-get-after-delete": "session_get_after_delete_err_404",
    # session end by timeout
    "session-get-after-timeout": "session_get_stopped_by_timeout",
    "sandbox-get-after-timeout": "sandbox_get_stopped_by_timeout",
}

secrets = [os.environ.get(k, "") for k in ("VERCEL_TOKEN", "VERCEL_TEAM_ID", "VERCEL_PROJECT_ID")]
state = {}
try:
    state = json.load(open(os.path.join(OUT, "state.json")))
except FileNotFoundError:
    pass
for vals in state.get("aliases", {}).values():
    secrets += [v for k, v in vals.items() if isinstance(v, str) and k != "name"]
    secrets += vals.get("hosts", []) + vals.get("subdomains", [])
secrets += list(state.get("exact", {}).values())
secrets = [s for s in secrets if s]

os.makedirs(DEST, exist_ok=True)
written = missing = 0
for src, dst in FIXTURES.items():
    path = os.path.join(OUT, "clean", src + ".json")
    if not os.path.exists(path):
        print("missing capture:", src)
        missing += 1
        continue
    doc = json.load(open(path))
    doc["response"].pop("header_names", None)
    # Rate-limit counters and lengths change per call; keep the header, not the moving value.
    hdr = doc["response"]["headers"]
    for k in ("x-ratelimit-remaining", "x-ratelimit-reset"):
        if k in hdr:
            hdr[k] = "<varies>"
    text = json.dumps(doc, indent=2) + "\n"
    if FORBIDDEN.search(text) or any(s in text for s in secrets):
        sys.exit("refusing to write %s: it still holds a secret pattern" % dst)
    with open(os.path.join(DEST, dst + ".json"), "w") as f:
        f.write(text)
    written += 1
print("fixtures written: %d, captures missing: %d, real values checked: %d" % (written, missing, len(secrets)))
