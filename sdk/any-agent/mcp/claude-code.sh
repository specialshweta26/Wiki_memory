#!/usr/bin/env bash
# Add Memoryx as an MCP server in Claude Code.
claude mcp add --transport http memoryx https://memoryx.onrender.com/mcp \
  --header "Authorization: Bearer ${MEMORYX_KEY:?set MEMORYX_KEY to a personal key}"
