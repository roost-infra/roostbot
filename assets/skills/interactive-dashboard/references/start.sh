#!/bin/bash
# Start a dashboard on PORT (default 8050) directly on the sandbox machine.
#
# There is no Docker engine in this sandbox, so this runs the server as a plain
# process: build the frontend if the project has one, then hand the port to uvicorn.
# Idempotent by design -- the platform does not restart processes for you, so after a
# workspace restart you re-run this same script and the preview URL works again.
set -eo pipefail
cd "$(dirname "$0")"

PORT=${PORT:-8050}
export PORT

# Already answering? Leave it alone.
if curl -sf "http://127.0.0.1:$PORT/" >/dev/null 2>&1; then
  echo "Already serving on port $PORT"
  exit 0
fi

# A stale process holding the port without answering is the one case worth killing.
fuser -k "$PORT/tcp" 2>/dev/null || true

# Complex tier only: build the SPA once, then let FastAPI serve frontend/dist/.
if [ -f frontend/package.json ] && [ ! -d frontend/dist ]; then
  echo "Building frontend..."
  ( cd frontend && npm install --prefer-offline --no-audit --no-fund && npm run build )
fi

echo "Starting server on port $PORT..."
exec python -m uvicorn server.main:app --host 0.0.0.0 --port "$PORT"
