#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

# Require Helm here so a missing binary cannot turn the Go checks into skips.
helm lint charts/livekit-sfu -f cmd/testdata/livekit-sfu/baseline.yaml \
  --set apiKeys.existingSecret=livekit-sfu-api-keys \
  --set webhook.enabled=true \
  --set webhook.apiKey=ci-key \
  --set 'webhook.urls={http://waddle.waddle-next.svc.cluster.local:3000/api/v1/livekit/webhook}'

# The production render substitutes a dummy valuesFrom key. Compile only
# chart tests here, keeping the provisioning CLI out of ordinary PR checks.
# Run every test in these files: a name filter would skip some without a word.
go test -count=1 -mod=readonly cmd/livekit_*_test.go cmd/gitops_test_helpers_test.go
python3 -B -m unittest discover -s scripts -p 'test_publish_livekit_chart.py'
