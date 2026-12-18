# kaji Release Manual Testing Checklist

Build the release candidate from this PR's release branch with `./install.sh` from the repository root.

## Use the following script to create a risk assessment and testing plan:
```
./workflow_recipes/release_risk_check/run.sh {{VERSION}}
```

It will generate an analysis report in `/tmp/release_report_final.md` and perform testing is necessary for high risk pr changes.

## Run the kaji self-test recipe

kaji run --recipe kaji-self-test.yaml

## Have kaji produce a test plan

Run the release candidate `kaji` binary and have it produce a test plan by pointing it at this PR. Use a prompt like

> Look at the notes in PR <release PR> and the report at `/tmp/release_report_final.md` and investigate potential risks in this release. After familiarizing yourself with the scope of each change, produce a suggested test plan that I should follow before publishing the release.

kaji will produce a plan. Follow this plan to finish testing.
