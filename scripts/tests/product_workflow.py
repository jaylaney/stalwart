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
step is reported. For the two older consumers only their dependency, their download, extraction
and verification steps and the order of that verification before any use of the binary are
fixed; the rest of those jobs is theirs. `ci_steps.check_workflow` calls it, so `ci_steps.py`,
the style job's "Check Gates" step and `test_gates.py`'s `WorkflowTests` cover it.

Standard library only.
"""
import retention_workflow

PRODUCER = "product-build"
CONSUMERS = ("caldav-client", "fresh-store", "upgrade-store")
UPGRADE_JOB = "upgrade-store"
WRITER_BINARY_SHA256 = "f32b7c5c0c799ba77f78eba3583119743410f31ba502b1688b83ac913d3a3d10"
WRITER_ARCHIVE_SHA256 = "ef9b4c81df9905f64c0ab5ae282b25cf1f52e179b276b0a0ae28f5825de5c7ef"
BINARY = '"$RUNNER_TEMP/product/stalwart"'
RELEASE = "steps.candidate.outputs.mode == 'release'"
BUILD = "steps.candidate.outputs.mode == 'build'"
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


def producer_job():
    return {
        "name": "Build Product",
        "needs": "style",
        "runs-on": "ubuntu-latest",
        "timeout-minutes": "60",
        "permissions": {"contents": "read", "actions": "read", "attestations": "read"},
        "outputs": {"source-commit": "${{ steps.identity.outputs.source-commit }}",
                    "binary-sha256": "${{ steps.identity.outputs.binary-sha256 }}"},
        "steps": [
            {"name": "Checkout", "uses": "actions/checkout@v7", "with": {"fetch-depth": "0"}},
            {"name": "Check candidate inputs", "id": "candidate",
             "env": {"INPUT_CANDIDATE_SHA": "${{ inputs.candidate-sha }}",
                     "INPUT_RELEASE_RUN_ID": "${{ inputs.release-run-id }}",
                     "INPUT_RELEASE_ARTIFACT_ID": "${{ inputs.release-artifact-id }}",
                     "INPUT_RELEASE_SHA256": "${{ inputs.release-sha256 }}"},
             "run": "python3 -I scripts/release/ci_candidate.py inputs"},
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
                     "RUN_ID": "${{ steps.candidate.outputs.run-id }}",
                     "ARTIFACT_ID": "${{ steps.candidate.outputs.artifact-id }}",
                     "EXPECTED_SHA": "${{ inputs.candidate-sha }}"},
             "run": "python3 -I scripts/release/ci_candidate.py release-run \\\n"
                    '  --run-id "$RUN_ID" --artifact-id "$ARTIFACT_ID" --commit "$EXPECTED_SHA"'},
            {"name": "Download release artifact", "if": RELEASE,
             "uses": "actions/download-artifact@v8",
             "with": {"artifact-ids": "${{ steps.candidate.outputs.artifact-id }}",
                      "run-id": "${{ steps.candidate.outputs.run-id }}",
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
             "env": {"RELEASE_SHA256": "${{ inputs.release-sha256 }}"},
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
        "timeout-minutes": "90",
        "permissions": {"contents": "read", "attestations": "read"},
        "steps": [
            {"name": "Checkout", "uses": "actions/checkout@v7"},
            {"name": "Set up Python", "uses": "actions/setup-python@v6",
             "with": {"python-version": "3.12"}},
            *consumer_steps(),
            {"name": "Download published writer", "env": {"GH_TOKEN": "${{ github.token }}"},
             "run": "gh release download fork-v0.4.0-beta.1 --repo jaylaney/stalwart --dir "
                    '"$RUNNER_TEMP/writer-download"'},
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
            {"name": "Seed with the writer and run every lane", "env": dict(CANDIDATE_ENV),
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
             "env": dict(CANDIDATE_ENV),
             "run": 'mkdir -p "$RUNNER_TEMP/upgrade-receipt"\n'
                    "python -I tests/product/upgrade_receipt.py \\\n"
                    '  --log-dir "$RUNNER_TEMP/upgrade-store-logs" \\\n'
                    '  --output "$RUNNER_TEMP/upgrade-receipt/upgrade-receipt.json" \\\n'
                    f"  --old-sha256 {WRITER_BINARY_SHA256} \\\n"
                    f"  --writer-archive-sha256 {WRITER_ARCHIVE_SHA256} \\\n"
                    '  --candidate-sha256 "$CANDIDATE_SHA256" '
                    '--candidate-source "$CANDIDATE_SOURCE" \\\n'
                    '  --candidate-run "$GITHUB_RUN_ID/$GITHUB_RUN_ATTEMPT"'},
            {"name": "Upload upgrade receipt", "if": "${{ !cancelled() }}",
             "uses": "actions/upload-artifact@v7.0.1",
             "with": {"name": "upgrade-store-receipt",
                      "path": "${{ runner.temp }}/upgrade-receipt/upgrade-receipt.json",
                      "retention-days": "14", "if-no-files-found": "error"}},
        ],
    }


def check_consumer(name, job):
    """A consumer that is not compared whole: its dependency and its verification before use."""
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
    window = steps[at:at + len(expected)]
    if [step.get("name") for step in window] != [step["name"] for step in expected]:
        problems.append(f"{where}: expected the steps {[step['name'] for step in expected]!r} "
                        "together, in order")
    else:
        for actual, contract in zip(window, expected):
            problems.extend(retention_workflow.compare(
                actual, contract, f"{where}, step {contract['name']}"))
    for index, step in enumerate(steps):
        uses_binary = "product/stalwart\"" in str(step.get("run", "")) and (
            step.get("name") != "Verify product binary")
        if uses_binary and index < at + len(expected):
            problems.append(f"{where}, step {step.get('name')!r}: uses the product binary "
                            "before it is verified")
    return problems


def check(jobs):
    """One line per difference between test.yml's product jobs and this contract."""
    return [problem.replace("the retention contract", "the product contract")
            for problem in _check(jobs)]


def _check(jobs):
    problems = []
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
