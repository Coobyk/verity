#!/usr/bin/env bash
# Dev/CI gate for the Blood workspace: compile check + unit tests.
set -euo pipefail

cd "$(dirname "$0")/.."

echo "==> blood pkg fetch"
blood pkg fetch

echo "==> blood check"
blood check

echo "==> blood test"
blood test

echo "==> blood workspace OK"
