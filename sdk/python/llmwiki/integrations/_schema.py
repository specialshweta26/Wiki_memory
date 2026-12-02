"""Pydantic argument models for ``ToolSpec`` JSON schemas (LangChain and CrewAI need one)."""

from __future__ import annotations

from typing import Any

from llmwiki.agent import ToolSpec

_TYPES: dict[str, type] = {"string": str, "integer": int, "number": float, "boolean": bool}


def args_model(spec: ToolSpec) -> Any:
    from pydantic import Field, create_model

    required = set(spec.parameters.get("required", []))
    fields: dict[str, Any] = {}
    for name, prop in spec.parameters.get("properties", {}).items():
        kind = _TYPES.get(prop.get("type", "string"), str)
        description = prop.get("description", "")
        if name in required:
            fields[name] = (kind, Field(..., description=description))
        else:
            fields[name] = (kind | None, Field(None, description=description))
    return create_model(f"{spec.name}_args", **fields)


def runner(spec: ToolSpec):
    """Drop unset optional arguments so the spec's own defaults apply."""

    def run(**kwargs: Any) -> str:
        return spec.run(**{key: value for key, value in kwargs.items() if value is not None})

    return run
