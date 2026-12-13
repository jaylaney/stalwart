# SPDX-FileCopyrightText: 2026 Stalwart contributors
# SPDX-License-Identifier: AGPL-3.0-only
"""The product candidate's contract in test.yml: its producer, its consumers and the upgrade gate.

The 1.2.3 upgrade's Task 11 part D. `product-build` builds the shipping product (or, on a manual
dispatch that selects one, verifies a `product-build.yml` release artifact) and exposes the
verified binary's `source-commit` and `binary-sha256`; `caldav-client`, `fresh-store` and
`upgrade-store` download it and check it against those outputs, their checkout and the
workflow's commit before anything runs it (`scripts/release/ci_candidate.py`). `upgrade-store`
verifies the published `0.4.0-beta.1` writer and runs the two-binary upgrade harness on both.

`check` compares test.yml's jobs with this contract and returns one line per difference. The
producer and the upgrade gate are compared whole (`retention_workflow.compare`: every key,
every step in order, every command), so a dropped, skipped, detached, reordered or substituted
step is reported. The manual dispatch's inputs are checked by the `style` job's first step after
its checkout, whose outputs carry the candidate mode, and every other job depends on `style`
(directly or through another job), so a refused dispatch fails before any other job starts.
For the two older consumers their dependency, their download, extraction and verification
steps, and their harness step are fixed: no step before the verification names the product
directory (`$RUNNER_TEMP/product`, spelled `$RUNNER_TEMP`, `${RUNNER_TEMP}` or
`${{ runner.temp }}`, or a bare `product/stalwart`), the harness step exists after it and is
compared whole with its contract (its name and its exact `run` command, which passes the
verified path as `--binary`; no `if`, `continue-on-error`, `env` or other key), and no other
later step names the directory. A path built any other way (another variable, a `cd`) is not
seen; the rest of those jobs is theirs. `ci_steps.check_workflow` calls it, so `ci_steps.py`,
the style job's "Check Gates" step and `test_gates.py`'s `WorkflowTests` cover it.

Standard library only.
"""
import re

import retention_workflow

PRODUCER = "product-build"
CONSUMERS = ("caldav-client", "fresh-store", "upgrade-store")
UPGRADE_JOB = "upgrade-store"
WRITER_BINARY_SHA256 = "f32b7c5c0c799ba77f78eba3583119743410f31ba502b1688b83ac913d3a3d10"
# The published writer's source commit (`ci_candidate.WRITER_COMMIT`), which the receipt requires.
WRITER_SOURCE = "adb417777a40658ef54acaf06b527dce8c6f8682"
WRITER_ARCHIVE_SHA256 = "ef9b4c81df9905f64c0ab5ae282b25cf1f52e179b276b0a0ae28f5825de5c7ef"
BINARY = '"$RUNNER_TEMP/product/stalwart"'
RELEASE = "needs.style.outputs.mode == 'release'"
BUILD = "needs.style.outputs.mode == 'build'"
STYLE = "style"
# Each older consumer's harness step, compared whole (external review F12): it invokes its
# harness on the verified binary, and nothing else.
HARNESS = {
    "caldav-client": {
        "name": "Third-party CalDAV suites and strict scheduling flows (plain and key)",
        "run": '"$RUNNER_TEMP/caldav-venv/bin/python" tests/caldav_client/runner.py \\\n'
               f"  --binary {BINARY} \\\n"
               '  --caldav-source "$RUNNER_TEMP/python-caldav" \\\n'
               '  --log-dir "$RUNNER_TEMP/caldav-client-logs"'},
    "fresh-store": {
        "name": "Fresh store create, restart and readback",
        "run": "python -B tests/product/fresh_store.py \\\n"
               f"  --binary {BINARY} \\\n"
               '  --log-dir "$RUNNER_TEMP/fresh-store-logs"'},
}
TEMP = re.compile(r"\$\{\{\s*runner\.temp\s*\}\}|\$\{RUNNER_TEMP\}")
PRODUCT = re.compile(r"\$RUNNER_TEMP/product(?![A-Za-z0-9_.-])|(?<!\$RUNNER_TEMP/)"
                     r"product/stalwart")
CANDIDATE_ENV = {
    "CANDIDATE_SOURCE": "${{ needs.product-build.outputs.source-commit }}",
    "CANDIDATE_SHA256": "${{ needs.product-build.outputs.binary-sha256 }}",
}
FORBIDDEN = {"if", "continue-on-error", "strategy", "container", "defaults"}


def consumer_steps():
    """The download, extraction and verification each consumer runs, in this order."""
    return [
        {"name": "Download product binary", "uses": "actions/download-artifact@v8",
         "with": {"name": "stalwart-product", "path": "${{ runner.temp }}/product"}},
        {"name": "Extract product binary",
         "run": 'tar -xf "$RUNNER_TEMP/product/stalwart-product.tar" -C "$RUNNER_TEMP/product"'},
        {"name": "Verify product binary",
         "env": {"PRODUCT_SOURCE": "${{ needs.product-build.outputs.source-commit }}",
                 "PRODUCT_SHA256": "${{ needs.product-build.outputs.binary-sha256 }}"},
         "run": f"python3 -I scripts/release/ci_candidate.py consumer --binary {BINARY}"},
    ]


def candidate_step():
    return {"name": "Check candidate inputs", "id": "candidate",
            "env": {"INPUT_CANDIDATE_SHA": "${{ inputs.candidate-sha }}",
                    "INPUT_RELEASE_RUN_ID": "${{ inputs.release-run-id }}",
                    "INPUT_RELEASE_ARTIFACT_ID": "${{ inputs.release-artifact-id }}",
                    "INPUT_RELEASE_SHA256": "${{ inputs.release-sha256 }}"},
            "run": "python3 -I scripts/release/ci_candidate.py inputs"}


STYLE_OUTPUTS = {"mode": "${{ steps.candidate.outputs.mode }}",
                 "run-id": "${{ steps.candidate.outputs.run-id }}",
                 "artifact-id": "${{ steps.candidate.outputs.artifact-id }}"}


def producer_job():
    return {
        "name": "Build Product",
        "needs": "style",
        "runs-on": "ubuntu-latest",
        "timeout-minutes": "60",
        "permissions": {"contents": "read", "actions": "read", "attestations": "read"},
        "outputs": {"source-commit": "${{ steps.identity.outputs.source-commit }}",
                    "binary-sha256": "${{ steps.identity.outputs.binary-sha256 }}",
                    "producing-run": "${{ steps.identity.outputs.producing-run }}"},
        "steps": [
            {"name": "Checkout", "uses": "actions/checkout@v7", "with": {"fetch-depth": "0"}},
            {"name": "Rust Cache", "if": BUILD, "uses": "Swatinem/rust-cache@v2"},
            {"name": "Verify release tooling",
             "run": "python3 -B -m unittest discover -s scripts/release -p 'test_*.py' -v"},
            {"name": "Build product (RocksDB, no enterprise or test mode)", "if": BUILD,
             "run": "cargo build --release --locked -p stalwart --no-default-features "
                    "--features rocks\n"
                    'mkdir -p "$RUNNER_TEMP/candidate"\n'
                    'cp target/release/stalwart "$RUNNER_TEMP/candidate/stalwart"'},
            {"name": "Check release artifact membership", "if": RELEASE,
             "env": {"GH_TOKEN": "${{ github.token }}",
                     "RUN_ID": "${{ needs.style.outputs.run-id }}",
                     "ARTIFACT_ID": "${{ needs.style.outputs.artifact-id }}",
                     "EXPECTED_SHA": "${{ inputs.candidate-sha }}"},
             "run": "python3 -I scripts/release/ci_candidate.py release-run \\\n"
                    '  --run-id "$RUN_ID" --artifact-id "$ARTIFACT_ID" --commit "$EXPECTED_SHA"'},
            {"name": "Download release artifact", "if": RELEASE,
             "uses": "actions/download-artifact@v8",
             "with": {"artifact-ids": "${{ needs.style.outputs.artifact-id }}",
                      "run-id": "${{ needs.style.outputs.run-id }}",
                      "github-token": "${{ github.token }}",
                      "merge-multiple": "true",
                      "path": "${{ runner.temp }}/release-artifact"}},
            {"name": "Verify release artifact", "if": RELEASE,
             "env": {"GH_TOKEN": "${{ github.token }}",
                     "EXPECTED_SHA": "${{ inputs.candidate-sha }}",
                     "RELEASE_SHA256": "${{ inputs.release-sha256 }}"},
             "run": "python3 -I scripts/release/ci_candidate.py release-files \\\n"
                    '  --directory "$RUNNER_TEMP/release-artifact" --commit "$EXPECTED_SHA" \\\n'
                    '  --sha256 "$RELEASE_SHA256" --output "$RUNNER_TEMP/candidate/stalwart"'},
            {"name": "Verify shipping identity",
             "run": "python3 scripts/release/verify_product.py \\\n"
                    '  --binary "$RUNNER_TEMP/candidate/stalwart" \\\n'
                    '  --source-commit "$(git rev-parse HEAD)" --ref "$GITHUB_REF" \\\n'
                    '  --inspect-elf --output "$RUNNER_TEMP/stalwart.provenance.json"'},
            {"name": "Record product identity", "id": "identity",
             "env": {"RELEASE_SHA256": "${{ inputs.release-sha256 }}",
                     "RELEASE_RUN_ID": "${{ needs.style.outputs.run-id }}"},
             "run": "python3 -I scripts/release/ci_candidate.py identity \\\n"
                    '  --binary "$RUNNER_TEMP/candidate/stalwart" \\\n'
                    '  --provenance "$RUNNER_TEMP/stalwart.provenance.json" \\\n'
                    '  --expected-sha256 "$RELEASE_SHA256"'},
            {"name": "Package product binary",
             "run": 'tar -C "$RUNNER_TEMP/candidate" -cf "$RUNNER_TEMP/stalwart-product.tar" '
                    "stalwart"},
            {"name": "Upload product binary", "uses": "actions/upload-artifact@v7.0.1",
             "with": {"name": "stalwart-product",
                      "path": "${{ runner.temp }}/stalwart-product.tar",
                      "retention-days": "1", "if-no-files-found": "error"}},
        ],
    }


def upgrade_job():
    return {
        "name": "Two-binary Store Upgrade",
        "needs": PRODUCER,
        "runs-on": "ubuntu-latest",
        "timeout-minutes": "120",
        "permissions": {"contents": "read", "attestations": "read"},
        "steps": [
            {"name": "Checkout", "uses": "actions/checkout@v7"},
            {"name": "Set up Python", "uses": "actions/setup-python@v6",
             "with": {"python-version": "3.12"}},
            *consumer_steps(),
            {"name": "Download published writer", "env": {"GH_TOKEN": "${{ github.token }}"},
             "run": "gh release download fork-v0.4.0-beta.1 --repo jaylaney/stalwart \\\n"
                    '  --dir "$RUNNER_TEMP/writer-download" --pattern SHA256SUMS \\\n'
                    "  --pattern stalwart-0.4.0-beta.1-x86_64-unknown-linux-gnu.tar.gz \\\n"
                    "  --pattern stalwart.provenance.json"},
            {"name": "Verify published writer", "env": {"GH_TOKEN": "${{ github.token }}"},
             "run": "python3 -I scripts/release/ci_candidate.py writer \\\n"
                    '  --download "$RUNNER_TEMP/writer-download" '
                    '--extract "$RUNNER_TEMP/writer-release" \\\n'
                    '  --output "$RUNNER_TEMP/writer/stalwart"'},
            {"name": "Rust Cache", "uses": "Swatinem/rust-cache@v2"},
            {"name": "Build inspector and passkey helper",
             "run": "cargo build --release --locked -p upgrade-store-inspector "
                    "-p upgrade-passkey-client"},
            {"name": "Check harness failure boundaries",
             "run": "python -B -m unittest discover -s tests/product -p 'test_upgrade_*.py' -v"},
            {"name": "Seed with the writer and run every lane", "id": "harness",
             "env": dict(CANDIDATE_ENV),
             "run": "python -B tests/product/upgrade_store.py \\\n"
                    '  --old-binary "$RUNNER_TEMP/writer/stalwart" \\\n'
                    f"  --candidate-binary {BINARY} \\\n"
                    "  --inspector target/release/upgrade-store-inspector \\\n"
                    "  --passkey-client target/release/upgrade-passkey-client \\\n"
                    f"  --old-sha256 {WRITER_BINARY_SHA256} \\\n"
                    '  --candidate-sha256 "$CANDIDATE_SHA256" '
                    '--candidate-source "$CANDIDATE_SOURCE" \\\n'
                    '  --timeout 4200 --log-dir "$RUNNER_TEMP/upgrade-store-logs"'},
            {"name": "Write upgrade receipt", "if": "${{ !cancelled() }}",
             "env": {**CANDIDATE_ENV,
                     "CANDIDATE_RUN": "${{ needs.product-build.outputs.producing-run }}",
                     "HARNESS_OUTCOME": "${{ steps.harness.outcome }}"},
             "run": 'mkdir -p "$RUNNER_TEMP/upgrade-receipt"\n'
                    "python -I tests/product/upgrade_receipt.py \\\n"
                    '  --log-dir "$RUNNER_TEMP/upgrade-store-logs" \\\n'
                    '  --output "$RUNNER_TEMP/upgrade-receipt/upgrade-receipt.json" \\\n'
                    f"  --old-sha256 {WRITER_BINARY_SHA256} \\\n"
                    f"  --writer-source {WRITER_SOURCE} \\\n"
                    f"  --writer-archive-sha256 {WRITER_ARCHIVE_SHA256} \\\n"
                    '  --candidate-sha256 "$CANDIDATE_SHA256" '
                    '--candidate-source "$CANDIDATE_SOURCE" \\\n'
                    '  --candidate-run "$CANDIDATE_RUN" --harness-outcome "$HARNESS_OUTCOME"'},
            {"name": "Upload upgrade receipt", "if": "${{ !cancelled() }}",
             "uses": "actions/upload-artifact@v7.0.1",
             "with": {"name": "upgrade-store-receipt",
                      "path": "${{ runner.temp }}/upgrade-receipt/upgrade-receipt.json",
                      "retention-days": "14", "if-no-files-found": "error"}},
        ],
    }


def strings(value):
    """Every string a step holds (its run, with and env values), quotes removed and the runner's
    temporary directory spelled one way."""
    if isinstance(value, dict):
        return "\n".join(strings(item) for item in value.values())
    if isinstance(value, list):
        return "\n".join(strings(item) for item in value)
    text = "" if value is None else str(value)
    return TEMP.sub("$RUNNER_TEMP", text.replace('"', "").replace("'", ""))


def check_consumer(name, job):
    """A consumer that is not compared whole: its dependency, its verification before use, its
    harness step compared whole with the contract (the exact command, which invokes the harness
    on the verified binary), and no other later step naming the product path."""
    where = f"job {name}"
    problems = []
    if job.get("needs") != PRODUCER:
        problems.append(f"{where}: needs is {job.get('needs')!r}, expected {PRODUCER!r}")
    for key in sorted(FORBIDDEN & set(job)):
        problems.append(f"{where}: has {key}")
    steps = [step for step in job.get("steps") or [] if isinstance(step, dict)]
    names = [step.get("name") for step in steps]
    expected = consumer_steps()
    first = expected[0]["name"]
    if names.count(first) != 1:
        return problems + [f"{where}: step {first!r} missing or not unique"]
    at = names.index(first)
    verified = at + len(expected)
    window = steps[at:verified]
    if [step.get("name") for step in window] != [step["name"] for step in expected]:
        problems.append(f"{where}: expected the steps {[step['name'] for step in expected]!r} "
                        "together, in order")
    else:
        for actual, contract in zip(window, expected):
            problems.extend(retention_workflow.compare(
                actual, contract, f"{where}, step {contract['name']}"))
    for step in steps[:at]:
        if PRODUCT.search(strings(step)):
            problems.append(f"{where}, step {step.get('name')!r}: uses the product binary "
                            "before it is verified")
    contract = HARNESS.get(name)
    if contract is None:
        return problems
    harness = contract["name"]
    label = f"{where}, step {harness!r}"
    if names.count(harness) != 1 or names.index(harness) < verified:
        problems.append(f"{label}: missing, not unique or before the verification")
    else:
        step = steps[names.index(harness)]
        for key in sorted({"if", "continue-on-error"} & set(step)):
            problems.append(f"{label}: has {key}")
        found = list(retention_workflow.compare(step, contract, label))
        if found:
            problems.append(f"{label}: does not invoke its harness on the verified binary "
                            "exactly as the contract states")
            problems.extend(found)
    for step in steps[verified:]:
        if step.get("name") != harness and PRODUCT.search(strings(step)):
            problems.append(f"{where}, step {step.get('name')!r}: names the product path after "
                            "its verification")
    return problems


def check_style(jobs):
    """Review B2: the dispatch's inputs are checked first, and every other job waits for it."""
    style = jobs.get(STYLE)
    if not isinstance(style, dict):
        return [f"job {STYLE}: missing"]
    problems = list(retention_workflow.compare(style.get("outputs"), STYLE_OUTPUTS,
                                               f"job {STYLE}.outputs"))
    steps = [step for step in style.get("steps") or [] if isinstance(step, dict)]
    names = [step.get("name") for step in steps]
    contract = candidate_step()
    if (len(steps) < 2 or names[0] != "Checkout"
            or not str(steps[0].get("uses", "")).startswith("actions/checkout@")
            or names[1] != contract["name"] or names.count(contract["name"]) != 1):
        problems.append(f"job {STYLE}: step {contract['name']!r} is not the one step right after "
                        "the checkout")
    else:
        problems.extend(retention_workflow.compare(steps[1], contract,
                                                   f"job {STYLE}, step candidate"))
    for name, job in jobs.items():
        if name == STYLE or not isinstance(job, dict):
            continue
        seen, pending = set(), [name]
        while pending:
            needs = jobs.get(pending.pop(), {})
            needs = needs.get("needs") if isinstance(needs, dict) else None
            for need in [needs] if isinstance(needs, str) else needs or []:
                if need not in seen:
                    seen.add(need)
                    pending.append(need)
        if STYLE not in seen:
            problems.append(f"job {name}: does not depend on {STYLE}, so it can start before "
                            "a refused dispatch fails")
    return problems


def check(jobs):
    """One line per difference between test.yml's product jobs and this contract."""
    return [problem.replace("the retention contract", "the product contract")
            for problem in _check(jobs)]


def _check(jobs):
    problems = check_style(jobs)
    for name, contract in ((PRODUCER, producer_job()), (UPGRADE_JOB, upgrade_job())):
        job = jobs.get(name)
        if not isinstance(job, dict):
            problems.append(f"job {name}: missing")
            continue
        problems.extend(retention_workflow.compare(job, contract, f"job {name}"))
    for name in CONSUMERS:
        if name == UPGRADE_JOB:
            continue
        job = jobs.get(name)
        if not isinstance(job, dict):
            problems.append(f"job {name}: missing")
            continue
        problems.extend(check_consumer(name, job))
    return problems
