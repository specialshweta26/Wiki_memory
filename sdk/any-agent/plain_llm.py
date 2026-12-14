"""Pattern 1: any LLM, no tools, no framework. Recall before the call, capture after it.

Works with every model, even one without tool calling: both brains go into
the system prompt, and the finished turn goes back to Memoryx, which extracts
what is worth remembering about the user.

    python plain_llm.py --user alice "What is our refund limit, and how do I like answers?"
"""

from __future__ import annotations

import argparse

from memoryx_http import Memoryx, chat


def answer(mx: Memoryx, user_id: str, question: str) -> str:
    # 1. Recall: the organisation brain and this user's brain, as text.
    knowledge = mx.search_knowledge(question)
    shared = mx.search_org_memory(question, user_id)
    about_user = mx.user_context(question, user_id)
    system = "\n\n".join(
        part
        for part in (
            "Answer from the company knowledge below and cite the source file. If it does not contain the answer, say so. "
            "Use what you know about the user to tailor the answer, never as a source of company facts.",
            "## Company knowledge\n" + "\n\n".join(f"[{h.get('path')}]\n{h.get('snippet', '')}" for h in knowledge) if knowledge else "",
            "## Organisation memory\n" + "\n".join(f"- {m['content']}" for m in shared) if shared else "",
            "## About this user\n" + about_user if about_user else "",
        )
        if part
    )
    # 2. The model: any OpenAI-compatible endpoint (see memoryx_http.chat).
    reply = chat([{"role": "system", "content": system}, {"role": "user", "content": question}]).get("content") or ""
    # 3. Capture: the server keeps what matters (preferences, facts, corrections).
    mx.capture(question, reply, user_id)
    return reply


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("question", nargs="+")
    parser.add_argument("--user", default="demo-user")
    args = parser.parse_args()
    print(answer(Memoryx(), args.user, " ".join(args.question)))
