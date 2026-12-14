"""Pattern 2: an LLM with tool calling, no framework. The model decides when to search or save.

The loop every agent framework runs, in 20 lines: send the tools, run each
tool call against Memoryx, send the results back, stop when the model answers.
The user's brain is also preloaded so the model doesn't have to ask.

    python tool_calling.py --user alice "Remember that I prefer short answers. What does our returns SOP say?"

The same tools in other formats: memoryx_http.anthropic_tools(), gemini_tools().
"""

from __future__ import annotations

import argparse
import json

from memoryx_http import Memoryx, chat, openai_tools, run_tool

SYSTEM = """You are the company's assistant with a second brain.
- Company questions: call search_knowledge (documents) or search_org_memory (shared decisions); cite the source file.
- The user: their memory is below; call search_memory for more. When they state a lasting preference or fact about
  themselves, call save_memory. Never treat their memory as company fact.
- A lesson everyone should know: propose_org_memory (an admin approves it)."""


def run(mx: Memoryx, user_id: str, question: str, max_steps: int = 6) -> str:
    about_user = mx.user_context(question, user_id)
    messages: list[dict] = [
        {"role": "system", "content": f"{SYSTEM}\n\n## About this user\n{about_user or '(nothing yet)'}"},
        {"role": "user", "content": question},
    ]
    for _ in range(max_steps):
        message = chat(messages, tools=openai_tools())
        messages.append(message)
        calls = message.get("tool_calls") or []
        if not calls:
            reply = message.get("content") or ""
            mx.capture(question, reply, user_id)
            return reply
        for call in calls:
            result = run_tool(mx, user_id, call["function"]["name"], call["function"].get("arguments") or "{}")
            messages.append({"role": "tool", "tool_call_id": call["id"], "content": result})
    return "Sorry, I couldn't finish that."


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("question", nargs="+")
    parser.add_argument("--user", default="demo-user")
    parser.add_argument("--trace", action="store_true", help="print the tool calls")
    args = parser.parse_args()
    if args.trace:
        import memoryx_http

        original = memoryx_http.run_tool

        def traced(mx, user_id, name, arguments):
            print(f"  → {name}({json.dumps(json.loads(arguments) if isinstance(arguments, str) else arguments)})")
            return original(mx, user_id, name, arguments)

        globals()["run_tool"] = traced
    print(run(Memoryx(), args.user, " ".join(args.question)))
