from pathlib import Path


WORKFLOWS = Path(__file__).resolve().parents[2] / ".github" / "workflows"


def test_oracle_staging_delegates_to_protected_main_without_secrets():
    caller = (WORKFLOWS / "oracle-staging.yml").read_text()
    assert "permissions: {}" in caller
    jobs = caller.split("\njobs:\n", 1)[1]
    assert jobs.splitlines() == [
        "  staging:",
        "    uses: Oteryn/Oteryn-Platform/.github/workflows/oracle-staging-deploy.yml@refs/heads/main",
    ]


def test_oracle_staging_deploy_uses_only_staging_runner_and_no_checkout():
    deploy = (WORKFLOWS / "oracle-staging-deploy.yml").read_text()
    triggers = deploy.split("\non:\n", 1)[1].split("\n\n", 1)[0]
    assert triggers == "  workflow_call:"
    assert "permissions: {}" in deploy
    assert "    environment: oracle-dev" in deploy
    assert "      group: staging-runners" in deploy
    assert "secrets" not in deploy
    assert "uses:" not in deploy
    assert deploy.count("      - name:") == 1
