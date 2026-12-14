#!/usr/bin/env bash
# Memoryx from any language or tool that can send HTTP: the five calls an agent needs.
# Usage: MEMORYX_KEY=lwk_... MEMORYX_PROJECT=ws_... ./curl-quickstart.sh [user-id]
set -euo pipefail
URL="${MEMORYX_URL:-https://memoryx.onrender.com}/api/v1/agent"
P="${MEMORYX_PROJECT:-current}"
USER_ID="${1:-demo-user}"
H=(-H "Authorization: Bearer ${MEMORYX_KEY:?set MEMORYX_KEY}" -H "Content-Type: application/json" -sS --fail-with-body)

echo "1. Save a memory about the user"
curl "${H[@]}" -X POST "$URL/projects/$P/memories" -d "{\"userId\":\"$USER_ID\",\"content\":\"Prefers answers as short bullet points.\"}"; echo

echo "2. Search the user's memory"
curl "${H[@]}" -X POST "$URL/projects/$P/memories/search" -d "{\"userId\":\"$USER_ID\",\"query\":\"how should answers look\"}"; echo

echo "3. Prompt-ready context about the user (paste into the system prompt)"
curl "${H[@]}" -X POST "$URL/projects/$P/context" -d "{\"userId\":\"$USER_ID\",\"query\":\"answer style\",\"scopes\":[\"user\"],\"maxTokens\":400}"; echo

echo "4. Search the organisation's documents"
curl "${H[@]}" -X POST "$URL/projects/$P/sources/search" -d '{"query":"refund policy","topK":3,"maxChars":600}' | head -c 1200; echo

echo "5. Capture a whole turn (the server extracts what to remember, in the background)"
CAPTURE=$(curl "${H[@]}" -X POST "$URL/projects/$P/memories" -d "{\"userId\":\"$USER_ID\",\"infer\":true,\"async\":true,\"messages\":[{\"role\":\"user\",\"content\":\"I'm based in Pune and work night shifts.\"},{\"role\":\"assistant\",\"content\":\"Noted.\"}]}")
echo "$CAPTURE"
EVENT=$(printf '%s' "$CAPTURE" | sed -n 's/.*"eventId":"\([^"]*\)".*/\1/p')

echo "6. Wait for the extraction to finish (GET …/memories/events/{eventId})"
for _ in $(seq 1 30); do
  STATUS=$(curl "${H[@]}" "$URL/projects/$P/memories/events/$EVENT" | sed -n 's/.*"status":"\([A-Z]*\)".*/\1/p')
  [ "$STATUS" != "PENDING" ] && break
  sleep 2
done
echo "extraction: $STATUS"

if [ "${CLEANUP:-}" = 1 ]; then
  echo "Cleanup: erase this user's memories"
  curl "${H[@]}" -X DELETE "$URL/projects/$P/memories?userId=$USER_ID"; echo
fi
