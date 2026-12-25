#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [[ "${KILN_E2E:-}" != "1" ]]; then
  echo "Refusing to touch a runtime. Set KILN_E2E=1 to opt in." >&2
  exit 2
fi

ENGINE="${KILN_ENGINE:-$ROOT/.build/Kiln.app/Contents/MacOS/kiln-engine}"
if [[ ! -x "$ENGINE" && -x "$ROOT/engine/target/release/kiln-engine" ]]; then
  ENGINE="$ROOT/engine/target/release/kiln-engine"
fi
if [[ ! -x "$ENGINE" ]]; then
  echo "Engine not found; build the app or set KILN_ENGINE to a kiln-engine binary." >&2
  exit 2
fi

if [[ $# -ne 1 || ! "$1" =~ ^(apple|docker|both)$ ]]; then
  echo "Usage: KILN_E2E=1 $0 apple|docker|both" >&2
  exit 2
fi
if [[ "$1" == apple && ( "${KILN_E2E_CHECKPOINTS:-0}" == 1 || "${KILN_E2E_K8S:-0}" == 1 ) ]]; then
  echo "Checkpoint and Kubernetes E2E tests require the Docker provider." >&2
  exit 2
fi

engine_json() {
  local result
  if ! result=$("$ENGINE" "$@" 2>&1); then
    printf 'Engine command failed: %s\n%s\n' "$*" "$result" >&2
    return 1
  fi
  if ! printf '%s\n' "$result" | python3 -c '
import json, sys
reply = json.load(sys.stdin)
if reply.get("error"):
    raise SystemExit(reply["error"])
' >/dev/null; then
    printf 'Engine command returned an error: %s\n%s\n' "$*" "$result" >&2
    return 1
  fi
  printf '%s\n' "$result"
}

engine_output() {
  engine_json "$@" | python3 -c 'import json, sys; print(json.load(sys.stdin).get("output", ""), end="")'
}

runtime_test() (
  local provider="$1"
  local image="${KILN_E2E_IMAGE:-alpine:3.22}"
  local id
  id="$(uuidgen | tr -d '-' | tr '[:upper:]' '[:lower:]' | cut -c1-12)"
  local name="kiln-e2e-${provider}-${id}"
  local checkpoint="${name}-restore"
  local container_created=0
  local image_pulled=0
  local namespace_created=0
  local namespace=""
  local kubeconfig=""

  finish() {
    local result=$?
    trap - EXIT INT TERM

    if [[ "$namespace_created" == 1 ]]; then
      if ! command "${KILN_KUBECTL:-kubectl}" --kubeconfig "$kubeconfig" delete namespace "$namespace" \
        --wait=true --timeout=120s >/dev/null; then
        echo "Failed to remove disposable Kubernetes namespace $namespace." >&2
        result=1
      fi
    fi
    if [[ "$container_created" == 1 ]]; then
      local remaining
      if remaining="$(engine_json "$provider" containers)"; then
        if printf '%s\n' "$remaining" | python3 -c '
import json, sys
name = sys.argv[1]
items = json.load(sys.stdin).get("items", [])
raise SystemExit(not any(item.get("name", "").strip("/") == name for item in items))
' "$name"; then
          engine_json "$provider" stop "$name" >/dev/null 2>&1 || true
          if ! engine_json "$provider" delete container "$name" >/dev/null; then
            echo "Failed to remove disposable container $name." >&2
            result=1
          fi
        fi
      else
        echo "Could not inspect the runtime to clean up $name." >&2
        result=1
      fi
    fi
    if [[ "$image_pulled" == 1 ]]; then
      if ! engine_json "$provider" delete image "$image" >/dev/null; then
        echo "Could not remove test-pulled image $image; it may now be in use." >&2
        result=1
      fi
    fi

    if [[ "$result" == 0 ]]; then
      echo "Runtime E2E tests passed for $provider; disposable resources were removed."
    fi
    exit "$result"
  }
  trap finish EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  local containers
  containers="$(engine_json "$provider" containers)"
  if ! printf '%s\n' "$containers" | python3 -c '
import json, sys
name = sys.argv[1]
items = json.load(sys.stdin).get("items", [])
raise SystemExit(any(item.get("name", "").strip("/") == name for item in items))
' "$name"; then
    echo "Generated container name already exists: $name" >&2
    exit 1
  fi

  local images
  images="$(engine_json "$provider" images)"
  if ! printf '%s\n' "$images" | python3 -c '
import json, sys
reference = sys.argv[1]
for item in json.load(sys.stdin).get("items", []):
    name = item.get("name", "").removeprefix("docker.io/library/")
    tag = item.get("source", "")
    if reference in (name, item.get("key", "")) or reference == f"{name}:{tag}":
        raise SystemExit(0)
raise SystemExit(1)
' "$image"; then
    engine_json "$provider" pull "$image" >/dev/null
    image_pulled=1
  fi

  container_created=1
  engine_json "$provider" run "$name" "$image" sh -c \
    'printf "kiln-e2e-started\n"; exec sleep 3600' >/dev/null

  local exec_output
  exec_output="$(engine_output "$provider" exec "$name" 'printf kiln-e2e-exec')"
  [[ "$exec_output" == *kiln-e2e-exec* ]] || {
    echo "Container exec did not return its marker." >&2
    exit 1
  }

  local logs
  logs="$(engine_output "$provider" logs "$name")"
  [[ "$logs" == *kiln-e2e-started* ]] || {
    echo "Container logs did not contain the startup marker." >&2
    exit 1
  }

  if [[ "$provider" == docker && "${KILN_E2E_CHECKPOINTS:-0}" == 1 ]]; then
    engine_json docker checkpoint-create "$name" "$checkpoint" >/dev/null
    local checkpoints
    checkpoints="$(engine_output docker checkpoint-list "$name")"
    [[ "$checkpoints" == *"$checkpoint"* ]] || {
      echo "Checkpoint list did not include $checkpoint." >&2
      exit 1
    }
    engine_json docker checkpoint-restore "$name" "$checkpoint" >/dev/null
    exec_output="$(engine_output docker exec "$name" 'printf kiln-e2e-restored')"
    [[ "$exec_output" == *kiln-e2e-restored* ]] || {
      echo "Restored container did not execute the verification command." >&2
      exit 1
    }
  elif [[ "${KILN_E2E_CHECKPOINTS:-0}" == 1 ]]; then
    echo "Skipping checkpoint E2E for Apple Container; it requires Docker." >&2
  fi

  engine_json "$provider" stop "$name" >/dev/null
  engine_json "$provider" start "$name" >/dev/null
  exec_output="$(engine_output "$provider" exec "$name" 'printf kiln-e2e-restarted')"
  [[ "$exec_output" == *kiln-e2e-restarted* ]] || {
    echo "Restarted container did not execute the verification command." >&2
    exit 1
  }

  if [[ "${KILN_E2E_K8S:-0}" == 1 ]]; then
    if [[ "$provider" != docker ]]; then
      echo "Skipping Kubernetes E2E for Apple Container; it requires Docker." >&2
    else
      local kubectl="${KILN_KUBECTL:-kubectl}"
      if ! command -v "$kubectl" >/dev/null 2>&1; then
        echo "kubectl is required when KILN_E2E_K8S=1." >&2
        exit 2
      fi

      local status
      status="$(engine_json docker k8s-status)"
      local phase
      phase="$(printf '%s\n' "$status" | python3 -c '
import json, sys
items = json.load(sys.stdin).get("items", [])
print(items[0].get("k8s", {}).get("phase", "") if items else "")
')"
      if [[ "$phase" != running ]]; then
        echo "Kubernetes must already be running; current phase is ${phase:-unknown}. This test will not enable or start the cluster." >&2
        exit 2
      fi

      kubeconfig="${KILN_E2E_KUBECONFIG:-$HOME/.kiln/k8s/kubeconfig}"
      if [[ ! -f "$kubeconfig" ]]; then
        echo "Kiln kubeconfig not found at $kubeconfig; fetch it in Settings before running this test." >&2
        exit 2
      fi
      local resource_id
      resource_id="$(uuidgen | tr -d '-' | tr '[:upper:]' '[:lower:]' | cut -c1-12)"
      namespace="kiln-e2e-$resource_id"
      local workload="kiln-e2e-$resource_id"
      command "$kubectl" --kubeconfig "$kubeconfig" create namespace "$namespace" >/dev/null
      namespace_created=1
      command "$kubectl" --kubeconfig "$kubeconfig" --namespace "$namespace" \
        create deployment "$workload" --image="${KILN_E2E_K8S_IMAGE:-busybox:1.36}" -- \
        sh -c 'sleep 3600' >/dev/null
      command "$kubectl" --kubeconfig "$kubeconfig" --namespace "$namespace" \
        create service clusterip "$workload" --tcp=80:80 >/dev/null
      command "$kubectl" --kubeconfig "$kubeconfig" --namespace "$namespace" \
        wait --for=condition=Available "deployment/$workload" --timeout=180s >/dev/null

      local pods services
      pods="$(engine_json docker pods --namespace "$namespace")"
      printf '%s\n' "$pods" | python3 -c '
import json, sys
namespace, prefix = sys.argv[1:]
items = json.load(sys.stdin).get("items", [])
if not any(item.get("name", "").startswith(prefix + "-") and item.get("k8s", {}).get("namespace") == namespace for item in items):
    raise SystemExit(f"Kiln did not list a pod for test deployment {namespace}/{prefix}")
' "$namespace" "$workload"
      services="$(engine_json docker services --namespace "$namespace")"
      printf '%s\n' "$services" | python3 -c '
import json, sys
namespace, name = sys.argv[1:]
items = json.load(sys.stdin).get("items", [])
if not any(item.get("name") == name and item.get("k8s", {}).get("namespace") == namespace for item in items):
    raise SystemExit(f"Kiln did not list test service {namespace}/{name}")
' "$namespace" "$workload"
    fi
  fi
)

case "$1" in
  apple|docker) runtime_test "$1" ;;
  both)
    runtime_test apple
    runtime_test docker
    ;;
esac
