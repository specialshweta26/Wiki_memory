"""Connector kinds: what the app's Settings → Connectors can set up.

A kind is declared once, here or in your own module, and the connector
runner publishes it to the server; the app builds its form from the fields
(dropdowns, secret inputs, folder and table pickers), and agents can create
connectors of that kind through the API. Nothing on the server is specific
to one kind.

    from llmwiki.connectors import Field, register_connector

    @register_connector(
        id="hubspot", label="HubSpot", category="CRM", default_mode="records",
        description="Contacts and deals from HubSpot.",
        fields=[
            Field("token", "Private app token", type="secret", required=True),
            Field("objects", "Objects", type="multiselect", options=["contacts", "deals"], default=["contacts"]),
        ],
    )
    def hubspot(values, ctx):
        return my_hubspot_dlt_source(values["token"], values["objects"])

    @hubspot.probe("test")
    def _(values, ctx):
        return {"message": "Connected"}

List your module in ``LLM_WIKI_CONNECTOR_PLUGINS`` (comma-separated module
names) on the runner, and the kind shows up in the app's dropdown.

``values`` holds the form's fields with secrets filled in (``"env:NAME"``
read from the runner's environment). A builder returns a dlt source or
resource. Probes answer the form within seconds: ``test`` (can we connect),
``discover`` (what is there: tables and columns, endpoints, files) and
``browse`` (folders to pick from).
"""

from __future__ import annotations

import importlib
import os
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Iterable
from urllib.parse import quote

FIELD_TYPES = ("text", "secret", "number", "select", "multiselect", "toggle", "folder", "file", "list", "tables", "records", "json", "textarea")
PROBES = ("test", "discover", "browse")
MODES = ("documents", "messages", "records")


@dataclass
class Field:
    """One input of a connector's form."""

    name: str
    label: str = ""
    type: str = "text"
    required: bool = False
    help: str = ""
    placeholder: str = ""
    default: Any = None
    #: For select / multiselect: values, or (value, label) pairs.
    options: Iterable[Any] = ()
    #: Show (and require) only when another field has one of these values.
    show_if: tuple[str, tuple[str, ...]] | None = None
    #: Grouped under "Advanced" in the form.
    advanced: bool = False

    def spec(self) -> dict[str, Any]:
        if self.type not in FIELD_TYPES:
            raise ValueError(f"field {self.name}: type must be one of {', '.join(FIELD_TYPES)}")
        out: dict[str, Any] = {"name": self.name, "label": self.label or self.name.replace("_", " ").capitalize(), "type": self.type}
        if self.required:
            out["required"] = True
        if self.help:
            out["help"] = self.help
        if self.placeholder:
            out["placeholder"] = self.placeholder
        if self.default is not None:
            out["default"] = self.default
        options = [{"value": o[0], "label": o[1]} if isinstance(o, (tuple, list)) else {"value": o, "label": str(o)} for o in self.options]
        if options:
            out["options"] = options
        if self.show_if:
            out["showIf"] = {"field": self.show_if[0], "values": list(self.show_if[1])}
        if self.advanced:
            out["advanced"] = True
        return out


@dataclass
class Context:
    """What a builder or probe may use from the runner."""

    roots: list[Path] = field(default_factory=list)
    state_dir: Path | None = None

    def check_folder(self, path: str) -> Path:
        """``path`` resolved, if it is inside a folder the runner may read."""
        folder = Path(str(path or "")).expanduser().resolve()
        if not any(folder == root or root in folder.parents for root in self.roots):
            allowed = ", ".join(map(str, self.roots)) or "none (set LLM_WIKI_CONNECTOR_ROOTS)"
            raise PermissionError(f"{folder} is outside the folders connectors may read: {allowed}")
        return folder


Builder = Callable[[dict[str, Any], Context], Any]
Probe = Callable[[dict[str, Any], Context], dict[str, Any]]


@dataclass
class ConnectorKind:
    id: str
    label: str
    build: Builder
    description: str = ""
    category: str = "Other"
    default_mode: str = "documents"
    modes: tuple[str, ...] = MODES
    fields: list[Field] = field(default_factory=list)
    #: Read in full each run, so rows deleted upstream are removed too.
    snapshot: bool = False
    probes: dict[str, Probe] = field(default_factory=dict)
    docs_url: str = ""

    def probe(self, action: str) -> Callable[[Probe], Probe]:
        """Decorator: answer a ``test``, ``discover`` or ``browse`` probe."""
        if action not in PROBES:
            raise ValueError(f"probe must be one of {', '.join(PROBES)}")

        def register(fn: Probe) -> Probe:
            self.probes[action] = fn
            return fn

        return register

    def spec(self) -> dict[str, Any]:
        out = {
            "id": self.id,
            "label": self.label,
            "description": self.description,
            "category": self.category,
            "defaultMode": self.default_mode,
            "modes": list(self.modes),
            "fields": [f.spec() for f in self.fields],
            "probes": sorted(set(self.probes) | {"browse"}),
        }
        if self.docs_url:
            out["docsUrl"] = self.docs_url
        return out


_KINDS: dict[str, ConnectorKind] = {}


def register_connector(
    *,
    id: str,
    label: str,
    fields: list[Field] | None = None,
    description: str = "",
    category: str = "Other",
    default_mode: str = "documents",
    modes: Iterable[str] = MODES,
    snapshot: bool = False,
    docs_url: str = "",
) -> Callable[[Builder], ConnectorKind]:
    """Decorator: make a builder function a connector kind (see module docs)."""
    if not id or not all(c.isalnum() or c in "_-" for c in id):
        raise ValueError("id must be letters, digits, _ or -")
    if default_mode not in MODES:
        raise ValueError(f"default_mode must be one of {', '.join(MODES)}")

    def register(build: Builder) -> ConnectorKind:
        kind = ConnectorKind(
            id=id, label=label, build=build, description=description, category=category, default_mode=default_mode,
            modes=tuple(modes), fields=list(fields or []), snapshot=snapshot, docs_url=docs_url,
        )
        kind.spec()  # validate the fields now, not when the app asks
        _KINDS[id] = kind
        return kind

    return register


def get_kind(kind_id: str) -> ConnectorKind:
    load_plugins()
    try:
        return _KINDS[kind_id]
    except KeyError:
        raise ValueError(f"unknown connector kind: {kind_id}") from None


def catalog() -> list[dict[str, Any]]:
    """Every registered kind, as the server and the app see it."""
    load_plugins()
    return [k.spec() for k in _KINDS.values()]


_loaded_plugins: set[str] = set()


def load_plugins(names: str | None = None) -> list[str]:
    """Import the modules in ``LLM_WIKI_CONNECTOR_PLUGINS`` (once each)."""
    raw = os.environ.get("LLM_WIKI_CONNECTOR_PLUGINS", "") if names is None else names
    loaded = []
    for name in (n.strip() for n in raw.split(",")):
        if name and name not in _loaded_plugins:
            importlib.import_module(name)
            _loaded_plugins.add(name)
            loaded.append(name)
    return loaded


def resolve_env(value: Any) -> Any:
    """Replace every ``"env:NAME"`` string with the environment variable's value."""
    if isinstance(value, str) and value.startswith("env:"):
        name = value[4:].strip()
        if name not in os.environ:
            raise KeyError(f"environment variable {name} is not set on the connector runner")
        return os.environ[name]
    if isinstance(value, dict):
        return {k: resolve_env(v) for k, v in value.items()}
    if isinstance(value, list):
        return [resolve_env(v) for v in value]
    return value


def form_values(kind: ConnectorKind, config: dict[str, Any], secrets: dict[str, str] | None) -> dict[str, Any]:
    """The form's values with defaults, secrets and env references filled in."""
    values: dict[str, Any] = {f.name: f.default for f in kind.fields if f.default is not None}
    values.update({k: v for k, v in (config or {}).items() if v is not None})
    values.update({k: v for k, v in (secrets or {}).items() if v})
    return resolve_env(values)


def run_probe(kind_id: str, action: str, config: dict[str, Any], secrets: dict[str, str] | None, ctx: Context) -> dict[str, Any]:
    kind = get_kind(kind_id)
    fn = kind.probes.get(action)
    if fn is None and action == "browse":
        # config: {"path": ..., "files": bool}; the same picker for every kind.
        return browse(str((config or {}).get("path") or ""), ctx, files=bool((config or {}).get("files")))
    if fn is None:
        raise ValueError(f"{kind.label} cannot answer '{action}'")
    return fn(form_values(kind, config, secrets), ctx)


def build_source(kind_id: str, config: dict[str, Any], secrets: dict[str, str] | None, ctx: Context) -> Any:
    kind = get_kind(kind_id)
    return kind.build(form_values(kind, config, secrets), ctx)


# ── Built-in kinds ─────────────────────────────────────────────────────

TEXT_TYPES = ("md", "markdown", "txt")


@register_connector(
    id="folder",
    label="Folder or file",
    category="Files",
    description="Markdown and text files: a whole folder (with its subfolders) or a single file. Changed files sync again; deleted ones are removed.",
    default_mode="documents",
    modes=("documents", "messages"),
    fields=[
        Field("path", "Folder or file", type="folder", required=True, help="Click Browse to pick a folder or a single file."),
        Field("suffixes", "File types", type="multiselect", options=[(s, f".{s}") for s in TEXT_TYPES], default=list(TEXT_TYPES), advanced=True),
    ],
)
def _folder(values: dict[str, Any], ctx: Context) -> Any:
    from llmwiki.dlt_sources import folder_files

    suffixes = {"." + str(s).lstrip(".").lower() for s in (values.get("suffixes") or TEXT_TYPES)}
    return folder_files(str(ctx.check_folder(values.get("path", ""))), suffixes=suffixes)


def browse(path: str, ctx: Context, *, files: bool = False) -> dict[str, Any]:
    """Subfolders (and files, if asked) of ``path``, or the allowed roots when
    empty: what the app's folder and file pickers show. Any kind gets it."""
    path = str(path or "").strip()
    if not path:
        return {"path": "", "parent": None, "folders": [{"name": str(r), "path": str(r)} for r in ctx.roots if r.is_dir()], "files": []}
    folder = ctx.check_folder(path)
    if folder.is_file():
        folder = folder.parent
    if not folder.is_dir():
        raise FileNotFoundError(f"not a folder: {folder}")
    folders: list[dict[str, str]] = []
    found: list[dict[str, Any]] = []
    for child in sorted(folder.iterdir(), key=lambda p: p.name.lower()):
        if child.name.startswith("."):
            continue
        if child.is_dir() and len(folders) < 500:
            folders.append({"name": child.name, "path": str(child)})
        elif files and child.is_file() and len(found) < 500:
            found.append({"name": child.name, "path": str(child), "size": child.stat().st_size})
    parent = folder.parent
    in_roots = any(parent == r or r in parent.parents for r in ctx.roots)
    return {"path": str(folder), "parent": str(parent) if in_roots and parent != folder else None, "folders": folders, "files": found}


@_folder.probe("test")
def _folder_test(values: dict[str, Any], ctx: Context) -> dict[str, Any]:
    folder = ctx.check_folder(values.get("path", ""))
    suffixes = {"." + str(s).lstrip(".").lower() for s in (values.get("suffixes") or TEXT_TYPES)}
    if folder.is_file():
        if folder.suffix.lower() not in suffixes:
            raise ValueError(f"{folder.name} is not one of the file types to sync ({', '.join(sorted(suffixes))})")
        return {"message": f"1 file to sync: {folder.name}", "files": 1}
    if not folder.exists():
        raise FileNotFoundError(f"not found: {folder}")
    count = 0
    for p in folder.rglob("*"):
        if p.is_file() and p.suffix.lower() in suffixes:
            count += 1
            if count >= 100_000:
                break
    return {"message": f"{count} file{'s' if count != 1 else ''} to sync in {folder}", "files": count}


SQL_ENGINES = [
    ("postgres", "PostgreSQL"),
    ("mysql", "MySQL / MariaDB"),
    ("mssql", "SQL Server"),
    ("oracle", "Oracle"),
    ("snowflake", "Snowflake"),
    ("bigquery", "BigQuery"),
    ("redshift", "Amazon Redshift"),
    ("databricks", "Databricks SQL"),
    ("sqlite", "SQLite file"),
    ("duckdb", "DuckDB file"),
    ("url", "Connection URL (any SQLAlchemy database)"),
]
#: Engines reached by host, port, database, user and password.
SERVER_ENGINES = ("postgres", "mysql", "mssql", "oracle", "redshift")
FILE_ENGINES = ("sqlite", "duckdb")
DEFAULT_PORTS = {"postgres": 5432, "mysql": 3306, "mssql": 1433, "oracle": 1521, "redshift": 5439}
DRIVERS = {"postgres": "postgresql", "mysql": "mysql+pymysql", "mssql": "mssql+pyodbc", "oracle": "oracle+oracledb", "redshift": "postgresql"}
DRIVER_HINTS = {
    "postgres": "psycopg2-binary",
    "redshift": "psycopg2-binary",
    "mysql": "pymysql",
    "mssql": "pyodbc (and the Microsoft ODBC driver)",
    "oracle": "oracledb",
    "snowflake": "snowflake-sqlalchemy",
    "bigquery": "sqlalchemy-bigquery",
    "databricks": "databricks-sqlalchemy",
    "duckdb": "duckdb-engine",
}


def sqlalchemy_url(url: str) -> str:
    """``postgres://`` (Heroku, Supabase, many dashboards) as SQLAlchemy spells it."""
    url = str(url or "").strip()
    return "postgresql://" + url[len("postgres://"):] if url.startswith("postgres://") else url


def _q(value: Any) -> str:
    return quote(str(value or ""), safe="")


def sql_url(values: dict[str, Any], ctx: Context) -> str:
    """The SQLAlchemy URL a SQL connector's form describes."""
    if values.get("connection"):  # connectors set up before the form had fields
        return sqlalchemy_url(values["connection"])
    engine = values.get("engine") or "url"
    if engine == "url":
        if not values.get("url"):
            raise ValueError("enter the connection URL")
        return sqlalchemy_url(values["url"])
    if engine in FILE_ENGINES:
        return f"{engine}:///{ctx.check_folder(values.get('file', ''))}"
    if engine == "snowflake":
        account = str(values.get("account") or "").strip()
        if not account:
            raise ValueError("enter the Snowflake account (e.g. xy12345.eu-west-1)")
        path = "/".join(_q(p) for p in (values.get("database"), values.get("schema")) if p)
        params = "&".join(f"{k}={_q(values[k])}" for k in ("warehouse", "role") if values.get(k))
        return f"snowflake://{_q(values.get('user'))}:{_q(values.get('password'))}@{_q(account)}/{path}{'?' + params if params else ''}"
    if engine == "bigquery":
        project = str(values.get("project") or "").strip()
        if not project:
            raise ValueError("enter the Google Cloud project")
        return f"bigquery://{_q(project)}/{_q(values.get('dataset'))}" if values.get("dataset") else f"bigquery://{_q(project)}"
    if engine == "databricks":
        host = str(values.get("host") or "").strip()
        if not host or not values.get("http_path"):
            raise ValueError("enter the Databricks host and HTTP path")
        if not str(values.get("schema") or "").strip():
            # Without one, the driver asks Databricks for a schema named "None".
            raise ValueError("enter the Databricks schema under Advanced → Schema (for example gold)")
        params = "&".join(f"{k}={_q(values[k])}" for k in ("http_path", "catalog", "schema") if values.get(k))
        return f"databricks://token:{_q(values.get('token'))}@{host}?{params}"
    if engine not in DRIVERS:
        raise ValueError(f"unknown database type: {engine}")
    host = str(values.get("host") or "").strip()
    if not host:
        raise ValueError("enter the database host")
    port = values.get("port") or DEFAULT_PORTS[engine]
    user, password = _q(values.get("user")), _q(values.get("password"))
    auth = f"{user}:{password}@" if password else (f"{user}@" if user else "")
    if engine == "oracle":
        return f"oracle+oracledb://{auth}{host}:{int(port)}/?service_name={_q(values.get('database'))}"
    url = f"{DRIVERS[engine]}://{auth}{host}:{int(port)}/{_q(values.get('database'))}"
    if engine == "mssql":
        url += "?driver=ODBC+Driver+18+for+SQL+Server&TrustServerCertificate=yes"
    if engine in ("postgres", "redshift") and (values.get("ssl") or engine == "redshift"):
        url += "?sslmode=require"
    return url


def _engine_kwargs(values: dict[str, Any]) -> dict[str, Any]:
    kwargs: dict[str, Any] = {"pool_pre_ping": True, "connect_args": _connect_args(values)}
    if values.get("engine") == "bigquery" and values.get("credentials_json"):
        import json as _json

        kwargs["credentials_info"] = _json.loads(values["credentials_json"])
    return kwargs


def _sql_engine(values: dict[str, Any], ctx: Context) -> Any:
    try:
        import sqlalchemy
    except ImportError as exc:
        raise RuntimeError("the connector runner needs SQLAlchemy: pip install \"llmwiki[dlt]\" sqlalchemy") from exc
    try:
        return sqlalchemy.create_engine(sql_url(values, ctx), **_engine_kwargs(values))
    except (ModuleNotFoundError, sqlalchemy.exc.NoSuchModuleError) as exc:
        hint = DRIVER_HINTS.get(str(values.get("engine")))
        raise RuntimeError(f"the driver for this database is not installed on the connector runner{f': pip install {hint}' if hint else ''}") from exc


def _connect_args(values: dict[str, Any]) -> dict[str, Any]:
    engine = values.get("engine")
    if engine in ("postgres", "redshift", "mysql"):
        return {"connect_timeout": 10}
    return {}


@register_connector(
    id="sql_database",
    label="SQL database",
    category="Databases",
    description="Tables of PostgreSQL, MySQL, SQL Server, Oracle, Snowflake, BigQuery, Redshift, Databricks, SQLite, DuckDB or any SQLAlchemy database. Each row becomes a record in the knowledge graph; foreign keys become links.",
    default_mode="records",
    snapshot=True,
    fields=[
        Field("engine", "Database", type="select", required=True, options=SQL_ENGINES, default="postgres"),
        Field("host", "Host", placeholder="db.example.com", required=True, show_if=("engine", SERVER_ENGINES + ("databricks",))),
        Field("port", "Port", type="number", placeholder="5432", show_if=("engine", SERVER_ENGINES)),
        Field("account", "Account", placeholder="xy12345.eu-west-1", required=True, show_if=("engine", ("snowflake",))),
        Field("project", "Google Cloud project", required=True, show_if=("engine", ("bigquery",))),
        Field("dataset", "Dataset", show_if=("engine", ("bigquery",))),
        Field("credentials_json", "Service account key (JSON)", type="secret", show_if=("engine", ("bigquery",)), help="Leave empty to use the runner's default Google credentials."),
        Field("http_path", "HTTP path", placeholder="/sql/1.0/warehouses/abc123", required=True, show_if=("engine", ("databricks",))),
        Field("catalog", "Catalog", show_if=("engine", ("databricks",))),
        Field("token", "Access token", type="secret", required=True, show_if=("engine", ("databricks",))),
        Field("database", "Database", required=True, show_if=("engine", SERVER_ENGINES + ("snowflake",)), help="For Oracle, the service name."),
        Field("warehouse", "Warehouse", show_if=("engine", ("snowflake",))),
        Field("role", "Role", show_if=("engine", ("snowflake",)), advanced=True),
        Field("user", "User", show_if=("engine", SERVER_ENGINES + ("snowflake",))),
        Field("password", "Password", type="secret", show_if=("engine", SERVER_ENGINES + ("snowflake",))),
        Field("ssl", "Require SSL", type="toggle", show_if=("engine", ("postgres",)), advanced=True),
        Field("file", "Database file", type="file", required=True, show_if=("engine", FILE_ENGINES), help="Path to the database file."),
        Field("url", "Connection URL", type="secret", required=True, show_if=("engine", ("url",)), placeholder="postgresql://user:password@host/db"),
        Field("schema", "Schema", placeholder="public", advanced=True),
        Field("tables", "Tables", type="tables", help="Load the tables, then tick the ones to sync. None ticked: all of them."),
        Field("records", "How rows become records", type="records", help="Per table: the column that names a row, and columns whose values are shared entities."),
    ],
)
def _sql(values: dict[str, Any], ctx: Context) -> Any:
    from dlt.sources.sql_database import sql_database

    credentials: Any = sql_url(values, ctx)
    if values.get("engine") == "bigquery" and values.get("credentials_json"):
        credentials = _sql_engine(values, ctx)
    kwargs: dict[str, Any] = {"credentials": credentials, "resolve_foreign_keys": True}
    if values.get("tables"):
        kwargs["table_names"] = list(values["tables"])
    if values.get("schema"):
        kwargs["schema"] = values["schema"]
    return sql_database(**kwargs)


@_sql.probe("test")
def _sql_test(values: dict[str, Any], ctx: Context) -> dict[str, Any]:
    import sqlalchemy

    engine = _sql_engine(values, ctx)
    try:
        with engine.connect() as conn:
            conn.execute(sqlalchemy.text("SELECT 1"))
            tables = sqlalchemy.inspect(conn).get_table_names(schema=values.get("schema") or None)
        return {"message": f"Connected to {engine.dialect.name}: {len(tables)} table{'s' if len(tables) != 1 else ''}", "tables": len(tables)}
    finally:
        engine.dispose()


PERSONAL_HINTS = ("email", "phone", "mobile", "password", "passwd", "ssn", "tax_id", "iban", "card", "address", "street", "birth", "dob", "salary", "token", "secret")


def looks_personal(column: str) -> bool:
    """Columns whose example values are not sent to the model."""
    c = column.lower()
    return any(h in c for h in PERSONAL_HINTS)


TEXT_TYPE_NAMES = ("char", "text", "string", "enum", "varchar", "citext")
NAME_HINTS = ("name", "title", "label", "full_name", "display_name", "subject", "username")
#: Abbreviated name columns (cust_nm, prd_name, str_desc).
NAME_SUFFIXES = ("_nm", "_name", "_title", "_label", "_desc")
#: Codes and states: good shared values, poor names for a row.
NOT_NAMES = ("status", "sts", "state", "type", "code", "flag", "tier", "category", "cat", "email", "phone")


def guess_name_column(text_cols: list[str]) -> str | None:
    """The column that names a row, or None (the row is named by its ID)."""
    lowered = {c: c.lower() for c in text_cols}
    for hint in NAME_HINTS:
        for c, low in lowered.items():
            if low == hint:
                return c
    for c, low in lowered.items():
        if low.endswith(NAME_SUFFIXES) or any(h in low for h in ("name", "title")):
            return c
    for c, low in lowered.items():
        if not any(low == n or low.endswith("_" + n) or low.startswith(n + "_") for n in NOT_NAMES) and not looks_personal(c):
            return c
    return None


def _is_text(type_name: str) -> bool:
    return any(t in type_name.lower() for t in TEXT_TYPE_NAMES)


@_sql.probe("discover")
def _sql_discover(values: dict[str, Any], ctx: Context) -> dict[str, Any]:
    """Tables with columns, keys, row counts and suggestions for the form."""
    import sqlalchemy

    engine = _sql_engine(values, ctx)
    schema = values.get("schema") or None
    out = []
    try:
        with engine.connect() as conn:
            inspector = sqlalchemy.inspect(conn)
            names = inspector.get_table_names(schema=schema)[:300]
            for name in names:
                columns = [{"name": c["name"], "type": str(c["type"])} for c in inspector.get_columns(name, schema=schema)]
                pk = (inspector.get_pk_constraint(name, schema=schema) or {}).get("constrained_columns") or []
                fks = [
                    {"columns": fk["constrained_columns"], "table": fk["referred_table"], "refColumns": fk["referred_columns"]}
                    for fk in inspector.get_foreign_keys(name, schema=schema)
                ]
                table = sqlalchemy.Table(name, sqlalchemy.MetaData(), *[sqlalchemy.Column(c["name"]) for c in columns], schema=schema)
                rows = None
                try:
                    rows = conn.execute(sqlalchemy.select(sqlalchemy.func.count()).select_from(table)).scalar()
                except Exception:  # noqa: BLE001 - a count is a nicety
                    pass
                fk_cols = {c for fk in fks for c in fk["columns"]}
                text_cols = [c["name"] for c in columns if _is_text(c["type"]) and c["name"] not in pk and c["name"] not in fk_cols]
                title = guess_name_column(text_cols)
                values_cols: list[str] = []
                if rows and rows <= 200_000:
                    for col in text_cols:
                        if col == title or len(values_cols) >= 6:
                            continue
                        try:
                            distinct = conn.execute(sqlalchemy.select(sqlalchemy.func.count(sqlalchemy.distinct(table.c[col])))).scalar() or 0
                        except Exception:  # noqa: BLE001
                            continue
                        if 1 < distinct <= max(3, min(50, rows // 2)):
                            values_cols.append(col)
                samples: dict[str, list[str]] = {}
                try:
                    for row in conn.execute(sqlalchemy.select(table).limit(8)).mappings():
                        for col, value in row.items():
                            if value is None or looks_personal(str(col)):
                                continue
                            seen = samples.setdefault(str(col), [])
                            text = str(value)[:40]
                            if text not in seen and len(seen) < 3:
                                seen.append(text)
                except Exception:  # noqa: BLE001 - examples are a nicety
                    pass
                out.append({
                    "name": name, "columns": columns, "primaryKey": pk, "foreignKeys": fks, "rows": rows,
                    "suggest": {"nameColumn": title, "valueColumns": values_cols}, "samples": samples,
                })
    finally:
        engine.dispose()
    return {"tables": out, "message": f"{len(out)} table{'s' if len(out) != 1 else ''}"}


REST_AUTH = [("none", "None"), ("bearer", "Bearer token"), ("api_key", "API key header"), ("basic", "Username and password")]


def rest_config(values: dict[str, Any]) -> dict[str, Any]:
    """A dlt ``rest_api`` config from the simple form (or the raw JSON one)."""
    raw = values.get("raw_config")
    if isinstance(raw, dict) and raw:
        return raw
    base = str(values.get("base_url") or "").strip()
    if not base:
        raise ValueError("enter the API's base URL")
    client: dict[str, Any] = {"base_url": base if base.endswith("/") else base + "/"}
    auth = values.get("auth") or "none"
    if auth == "bearer":
        client["auth"] = {"type": "bearer", "token": values.get("token") or ""}
    elif auth == "api_key":
        client["auth"] = {"type": "api_key", "name": values.get("header_name") or "X-API-Key", "api_key": values.get("token") or "", "location": "header"}
    elif auth == "basic":
        client["auth"] = {"type": "http_basic", "username": values.get("username") or "", "password": values.get("password") or ""}
    if values.get("paginator") and values["paginator"] != "auto":
        client["paginator"] = values["paginator"]
    resources = []
    for endpoint in values.get("endpoints") or []:
        path, _, query = str(endpoint).strip().partition("?")
        if not path:
            continue
        params = dict(p.split("=", 1) for p in query.split("&") if "=" in p)
        spec: dict[str, Any] = {"path": path.strip("/"), "params": params}
        if values.get("data_selector"):
            spec["data_selector"] = values["data_selector"]
        resources.append({
            "name": path.strip("/").replace("/", "_") or "items",
            "endpoint": spec,
            "primary_key": values.get("primary_key") or "id",
            "write_disposition": "merge",
        })
    if not resources:
        raise ValueError("add at least one endpoint")
    return {"client": client, "resources": resources}


@register_connector(
    id="rest_api",
    label="REST API",
    category="APIs",
    description="Any JSON API: pick the endpoints, how to sign in, and which fields are the title and link.",
    default_mode="documents",
    fields=[
        Field("base_url", "Base URL", placeholder="https://api.example.com/v1/", help="Required unless the advanced dlt config is set."),
        Field("auth", "Sign-in", type="select", options=REST_AUTH, default="none"),
        Field("token", "Token or API key", type="secret", required=True, show_if=("auth", ("bearer", "api_key"))),
        Field("header_name", "Header name", default="X-API-Key", show_if=("auth", ("api_key",))),
        Field("username", "Username", show_if=("auth", ("basic",))),
        Field("password", "Password", type="secret", show_if=("auth", ("basic",))),
        Field("endpoints", "Endpoints", type="list", placeholder="issues?state=all", help="One per line, relative to the base URL."),
        Field("primary_key", "ID field", default="id"),
        Field("title_column", "Title field", placeholder="title", help="Load the fields to choose from a list."),
        Field("url_column", "Link field", placeholder="html_url"),
        Field("data_selector", "Items are under", placeholder="data.items", advanced=True, help="Where the list sits in each response, when it is not the top level."),
        Field("paginator", "Pages", type="select", options=[("auto", "Detect"), ("header_link", "Link header"), ("json_link", "Next link in body"), ("offset", "Offset"), ("page_number", "Page number"), ("single_page", "Single page")], default="auto", advanced=True),
        Field("raw_config", "dlt rest_api config (JSON)", type="json", advanced=True, help="For anything the form cannot say; replaces the fields above."),
    ],
)
def _rest(values: dict[str, Any], ctx: Context) -> Any:
    from dlt.sources.rest_api import rest_api_source

    return rest_api_source(rest_config(values))


def _first_items(values: dict[str, Any]) -> tuple[str, list[dict[str, Any]]]:
    import json
    import urllib.request
    from base64 import b64encode

    config = rest_config(values)
    client = config["client"]
    resource = config["resources"][0]
    endpoint = resource["endpoint"] if isinstance(resource, dict) else {"path": str(resource)}
    url = client["base_url"] + endpoint.get("path", "")
    params = "&".join(f"{quote(str(k))}={quote(str(v))}" for k, v in (endpoint.get("params") or {}).items())
    request = urllib.request.Request(url + (f"?{params}" if params else ""), headers={"accept": "application/json", "user-agent": "agilitas-mind-connector"})
    auth = client.get("auth") or {}
    if auth.get("type") == "bearer":
        request.add_header("authorization", f"Bearer {auth.get('token')}")
    elif auth.get("type") == "api_key":
        request.add_header(auth.get("name") or "X-API-Key", str(auth.get("api_key") or ""))
    elif auth.get("type") == "http_basic":
        request.add_header("authorization", "Basic " + b64encode(f"{auth.get('username')}:{auth.get('password')}".encode()).decode())
    with urllib.request.urlopen(request, timeout=20) as response:
        data = json.loads(response.read() or b"null")
    selector = endpoint.get("data_selector")
    if selector:
        for part in str(selector).split("."):
            data = data.get(part) if isinstance(data, dict) else None
    if isinstance(data, dict):
        data = next((v for v in data.values() if isinstance(v, list)), [data])
    items = [d for d in (data or []) if isinstance(d, dict)]
    return url, items


@_rest.probe("test")
def _rest_test(values: dict[str, Any], ctx: Context) -> dict[str, Any]:
    url, items = _first_items(values)
    return {"message": f"Reached {url}: {len(items)} item{'s' if len(items) != 1 else ''} on the first page"}


@_rest.probe("discover")
def _rest_discover(values: dict[str, Any], ctx: Context) -> dict[str, Any]:
    url, items = _first_items(values)
    fields: list[str] = []
    for item in items[:20]:
        for key, value in item.items():
            if key not in fields and not isinstance(value, (dict, list)):
                fields.append(key)
    title = next((f for f in ("title", "name", "subject", "summary") if f in fields), None)
    link = next((f for f in ("html_url", "url", "link", "permalink", "web_url") if f in fields), None)
    return {"fields": fields, "sample": items[:3], "suggest": {"title_column": title, "url_column": link}, "message": f"{len(fields)} fields from {url}"}


GITHUB_RESOURCES = [("issues", "Issues"), ("pulls", "Pull requests"), ("releases", "Releases")]


def github_config(values: dict[str, Any]) -> dict[str, Any]:
    repo = str(values.get("repo") or "").strip().strip("/")
    if repo.startswith("https://github.com/"):
        repo = repo[len("https://github.com/"):]
    if repo.count("/") != 1:
        raise ValueError("enter the repository as owner/name")
    client: dict[str, Any] = {"base_url": f"https://api.github.com/repos/{repo}/", "paginator": "header_link"}
    if values.get("token"):
        client["auth"] = {"type": "bearer", "token": values["token"]}
    resources = []
    for name in values.get("resources") or ["issues"]:
        params = {"state": "all", "per_page": 100} if name in ("issues", "pulls") else {"per_page": 100}
        resources.append({"name": name, "endpoint": {"path": name, "params": params}, "primary_key": "id", "write_disposition": "merge"})
    return {"client": client, "resources": resources}


@register_connector(
    id="github",
    label="GitHub repository",
    category="APIs",
    description="Issues, pull requests and releases of a GitHub repository.",
    default_mode="documents",
    fields=[
        Field("repo", "Repository", required=True, placeholder="owner/name"),
        Field("token", "Access token", type="secret", help="Needed for private repositories; raises the rate limit for public ones."),
        Field("resources", "What to sync", type="multiselect", options=GITHUB_RESOURCES, default=["issues"]),
    ],
)
def _github(values: dict[str, Any], ctx: Context) -> Any:
    from dlt.sources.rest_api import rest_api_source

    return rest_api_source(github_config(values))


@_github.probe("test")
def _github_test(values: dict[str, Any], ctx: Context) -> dict[str, Any]:
    import json
    import urllib.request

    config = github_config(values)
    request = urllib.request.Request(config["client"]["base_url"].rstrip("/"), headers={"accept": "application/vnd.github+json", "user-agent": "agilitas-mind-connector"})
    if values.get("token"):
        request.add_header("authorization", f"Bearer {values['token']}")
    with urllib.request.urlopen(request, timeout=20) as response:
        repo = json.loads(response.read())
    return {"message": f"Found {repo.get('full_name')} ({'private' if repo.get('private') else 'public'}, {repo.get('open_issues_count', 0)} open issues and pull requests)"}


@register_connector(
    id="mongodb",
    label="MongoDB",
    category="Databases",
    description="Collections of a MongoDB database. Each document becomes a record; fields like customer_id link to the customers collection.",
    default_mode="records",
    snapshot=True,
    fields=[
        Field("url", "Connection URL", type="secret", required=True, placeholder="mongodb+srv://user:password@cluster.example.net"),
        Field("database", "Database", required=True),
        Field("tables", "Collections", type="tables", help="Load the collections, then tick the ones to sync. None ticked: all of them."),
        Field("records", "How documents become records", type="records"),
    ],
)
def _mongodb(values: dict[str, Any], ctx: Context) -> Any:
    import dlt

    def documents(name: str) -> Any:
        @dlt.resource(name=name, primary_key="_id", write_disposition="merge")
        def collection() -> Any:
            client = _mongo_client(values)
            try:
                for doc in client[values["database"]][name].find():
                    yield _plain(doc)
            finally:
                client.close()

        return collection()

    names = values.get("tables") or _mongo_collections(values)
    return [documents(n) for n in names]


def _mongo_client(values: dict[str, Any]) -> Any:
    try:
        import pymongo
    except ImportError as exc:
        raise RuntimeError("the MongoDB driver is not installed on the connector runner: pip install pymongo") from exc
    return pymongo.MongoClient(values["url"], serverSelectionTimeoutMS=10_000)


def _mongo_collections(values: dict[str, Any]) -> list[str]:
    client = _mongo_client(values)
    try:
        return sorted(n for n in client[values["database"]].list_collection_names() if not n.startswith("system."))
    finally:
        client.close()


def _plain(value: Any) -> Any:
    """BSON values as JSON ones (ObjectId and dates as text)."""
    if isinstance(value, dict):
        return {str(k): _plain(v) for k, v in value.items()}
    if isinstance(value, list):
        return [_plain(v) for v in value]
    if isinstance(value, (str, int, float, bool)) or value is None:
        return value
    return str(value)


def infer_documents(name: str, docs: list[dict[str, Any]], collections: list[str]) -> dict[str, Any]:
    """A collection's shape from sampled documents: fields with types, and
    links guessed from ``<thing>_id`` fields that name another collection."""
    types: dict[str, set[str]] = {}
    samples: dict[str, list[str]] = {}
    for doc in docs:
        for key, value in doc.items():
            types.setdefault(key, set()).add(type(value).__name__ if value is not None else "null")
            if value is not None and not isinstance(value, (dict, list)) and not looks_personal(key):
                seen = samples.setdefault(key, [])
                text = str(value)[:40]
                if text not in seen and len(seen) < 3:
                    seen.append(text)
    columns = [{"name": k, "type": "|".join(sorted(t - {"null"}) or ["null"])} for k, t in types.items()]
    fks = []
    for key in types:
        stem = key[:-3] if key.endswith("_id") else (key[:-2] if key.endswith("Id") else "")
        if not stem:
            continue
        target = next((c for c in collections if c.lower() in (stem.lower(), stem.lower() + "s", stem.lower() + "es", stem.lower()[:-1] + "ies") and c != name), None)
        if target:
            fks.append({"columns": [key], "table": target, "refColumns": ["_id"], "inferred": True})
    return {"name": name, "columns": columns, "primaryKey": ["_id"], "foreignKeys": fks, "samples": samples}


@_mongodb.probe("test")
def _mongodb_test(values: dict[str, Any], ctx: Context) -> dict[str, Any]:
    names = _mongo_collections(values)
    return {"message": f"Connected: {len(names)} collection{'s' if len(names) != 1 else ''} in {values['database']}"}


@_mongodb.probe("discover")
def _mongodb_discover(values: dict[str, Any], ctx: Context) -> dict[str, Any]:
    client = _mongo_client(values)
    try:
        db = client[values["database"]]
        names = sorted(n for n in db.list_collection_names() if not n.startswith("system."))[:300]
        tables = []
        for name in names:
            docs = [_plain(d) for d in db[name].find().limit(200)]
            table = infer_documents(name, docs, names)
            table["rows"] = db[name].estimated_document_count()
            tables.append(table)
    finally:
        client.close()
    return {"tables": tables, "message": f"{len(tables)} collection{'s' if len(tables) != 1 else ''}"}


def mapping_for(kind: ConnectorKind, values: dict[str, Any]) -> dict[str, Any]:
    """How synced rows are mapped (``agilitas_mind`` arguments), from the form."""
    given = dict(values.get("mapping") or {})
    for key in ("id_column", "title_column", "url_column"):
        if values.get(key) and key not in given:
            given[key] = values[key]
    if kind.id == "github":
        given.setdefault("title_column", "title")
        given.setdefault("url_column", "html_url")
    records = values.get("records")
    if isinstance(records, dict) and records:
        given["records"] = {table: {k: v for k, v in spec.items() if v not in (None, "", [])} for table, spec in records.items() if isinstance(spec, dict)}
    return given
