"""Runs INSIDE a Django project's interpreter and prints its structure as one JSON document.

Invoked by codemode_tools.django as `python django_dump.py` with DJANGO_SETTINGS_MODULE set and
cwd = the project dir. Every section is best-effort: a failure becomes {"error": ...} so a missing
database still yields models and urls. Imports only stdlib + Django.
"""

import inspect
import json
import os
import re
import sys
import traceback

MARK = "<<<CODEMODE-TOOLS-DJANGO>>>"
# Secret-name regexes from ot (its shared list plus the project's `secret_patterns`). Without them
# every setting with a value is masked: failing closed beats a second copy of the list.
SECRET_NAMES = json.loads(os.environ.get("OT_SECRET_NAMES") or '[""]')
SECRET = re.compile("|".join(f"(?:{p})" for p in SECRET_NAMES), re.IGNORECASE)
# URL userinfo: `user:pw@` (user may be empty: `redis://:pw@host`) or a lone `token@`. The
# password runs to the last `@` before whitespace or a quote (over-masks rather than leaks).
URL_USERINFO = re.compile(r"""([a-z][a-z0-9+.-]*://)(?:([^:/?#@\s"']*):[^\s"']*|[^:/?#@\s"']+)@""",
                          re.IGNORECASE)
MAX_DEPTH = 20


def where(obj):
    try:
        obj = inspect.unwrap(obj)
        f = inspect.getsourcefile(obj)
        line = inspect.getsourcelines(obj)[1]
        return f"{os.path.relpath(f)}:{line}" if f else None
    except Exception:
        return None


def dotted(obj):
    mod = getattr(obj, "__module__", None)
    qn = getattr(obj, "__qualname__", None) or getattr(obj, "__name__", None) or type(obj).__name__
    return f"{mod}.{qn}" if mod else qn


def section(fn):
    try:
        return fn()
    except Exception as err:
        return {"error": f"{type(err).__name__}: {err}", "trace": traceback.format_exc(limit=3)[-800:]}


def model_label(m):
    return f"{m._meta.app_label}.{m.__name__}" if m is not None and not isinstance(m, str) else m


def dump_models():
    from django.apps import apps

    out = {}
    for m in apps.get_models(include_auto_created=False):
        meta = m._meta
        fields, reverse = [], []
        for f in meta.get_fields(include_hidden=False):
            if f.auto_created and not f.concrete:
                reverse.append({
                    "name": f.get_accessor_name() if hasattr(f, "get_accessor_name") else f.name,
                    "from": f"{model_label(f.related_model)}.{f.field.name}" if hasattr(f, "field") else None,
                    "kind": "o2o" if f.one_to_one else ("m2m" if f.many_to_many else "fk"),
                })
                continue
            row = {"name": f.name, "type": f.get_internal_type() if hasattr(f, "get_internal_type") else type(f).__name__}
            col = getattr(f, "column", None)
            if col and col != f.name:
                row["column"] = col
            if getattr(f, "primary_key", False):
                row["pk"] = True
            if getattr(f, "null", False):
                row["null"] = True
            if getattr(f, "unique", False) and not getattr(f, "primary_key", False):
                row["unique"] = True
            if getattr(f, "db_index", False):
                row["index"] = True
            ml = getattr(f, "max_length", None)
            if ml:
                row["max_length"] = ml
            if getattr(f, "choices", None):
                row["choices"] = [c[0] for c in f.choices][:20]
            if hasattr(f, "has_default") and f.has_default():
                d = f.default
                row["default"] = dotted(d) if callable(d) else repr(d)[:60]
            if f.is_relation and f.related_model is not None:
                row["to"] = model_label(f.related_model)
                row["rel"] = "o2o" if f.one_to_one else ("m2m" if f.many_to_many else "fk")
                rf = getattr(f, "remote_field", None)
                od = getattr(rf, "on_delete", None)
                if od:
                    row["on_delete"] = od.__name__
                rn = getattr(rf, "related_name", None)
                if rn:
                    row["related_name"] = rn
            if getattr(f, "generic", False) or type(f).__name__ == "GenericForeignKey":
                row["generic"] = True
            fields.append(row)
        info = {
            "class": dotted(m),
            "where": where(m),
            "table": meta.db_table,
            "fields": fields,
        }
        if reverse:
            info["reverse"] = reverse
        bases = [dotted(b) for b in m.__mro__[1:] if not b.__module__.startswith(("django.", "builtins"))
                 and b is not object]
        if bases:
            info["bases"] = bases
        if not meta.managed:
            info["managed"] = False
        if meta.proxy:
            info["proxy_of"] = model_label(meta.concrete_model)
        if meta.ordering:
            info["ordering"] = [str(o) for o in meta.ordering]
        if meta.unique_together:
            info["unique_together"] = [list(u) for u in meta.unique_together]
        cons = [{"name": c.name, "type": type(c).__name__, "fields": list(getattr(c, "fields", []) or []),
                 "condition": str(c.condition) if getattr(c, "condition", None) else None,
                 "check": str(getattr(c, "condition", None) or getattr(c, "check", "")) if type(c).__name__ == "CheckConstraint" else None}
                for c in meta.constraints]
        if cons:
            info["constraints"] = [{k: v for k, v in c.items() if v} for c in cons]
        idx = [{"name": i.name, "fields": list(i.fields)} for i in meta.indexes]
        if idx:
            info["indexes"] = idx
        managers = [mg.name for mg in meta.managers if mg.name != "objects" or type(mg).__module__ != "django.db.models.manager"]
        if managers:
            info["managers"] = [f"{mg.name}:{dotted(type(mg))}" for mg in meta.managers]
        out[model_label(m)] = info
    return out


def walk_urls(resolver, prefix="", ns=None, out=None, conf=None):
    from django.urls import URLPattern, URLResolver

    out = [] if out is None else out
    for p in resolver.url_patterns:
        pat = prefix + str(p.pattern)
        if isinstance(p, URLResolver):
            sub_ns = ":".join(x for x in (ns, p.namespace) if x) or None
            walk_urls(p, pat, sub_ns, out, conf)
        elif isinstance(p, URLPattern):
            cb = p.callback
            view = getattr(cb, "view_class", None) or getattr(cb, "cls", None) or cb
            row = {"pattern": pat, "view": dotted(view)}
            actions = getattr(cb, "actions", None)
            if actions:
                row["actions"] = actions
            if p.name:
                row["name"] = f"{ns}:{p.name}" if ns else p.name
            w = where(view)
            if w:
                row["where"] = w
            if conf:
                row["urlconf"] = conf
            out.append(row)
    return out


def dump_urls():
    from django.conf import settings
    from django.urls import get_resolver

    confs = [settings.ROOT_URLCONF]
    hostconf = getattr(settings, "ROOT_HOSTCONF", None)
    if hostconf:  # django-hosts
        try:
            import importlib

            for h in getattr(importlib.import_module(hostconf), "host_patterns", []):
                if h.urlconf not in confs:
                    confs.append(h.urlconf)
        except Exception:
            pass
    extra = os.environ.get("CMT_EXTRA_URLCONFS", "")
    confs += [c for c in extra.split(",") if c and c not in confs]
    out = []
    for c in confs:
        try:
            walk_urls(get_resolver(c), out=out, conf=c if len(confs) > 1 else None)
        except Exception as err:
            out.append({"urlconf": c, "error": f"{type(err).__name__}: {err}"})
    return out


def dump_migrations():
    from django.apps import apps
    from django.db import connection
    from django.db.migrations.autodetector import MigrationAutodetector
    from django.db.migrations.loader import MigrationLoader
    from django.db.migrations.questioner import NonInteractiveMigrationQuestioner
    from django.db.migrations.state import ProjectState

    db_error = None
    try:
        connection.ensure_connection()
        loader = MigrationLoader(connection, ignore_no_migrations=True)
    except Exception as err:
        db_error = f"{type(err).__name__}: {err}"
        loader = MigrationLoader(None, ignore_no_migrations=True)
    out = {}
    if db_error:
        out["db_error"] = db_error[:300]
    else:
        applied = set(loader.applied_migrations)
        unapplied = [f"{a}.{n}" for (a, n) in loader.graph.nodes if (a, n) not in applied]
        out["unapplied"] = sorted(unapplied)
        orphan = [f"{a}.{n}" for (a, n) in applied if (a, n) not in loader.graph.nodes]
        if orphan:
            out["applied_not_on_disk"] = sorted(orphan)[:50]
    conflicts = loader.detect_conflicts()
    if conflicts:
        out["conflicts"] = {k: list(v) for k, v in conflicts.items()}
    out["leaf"] = {app: sorted(n for a, n in loader.graph.leaf_nodes() if a == app)
                   for app in sorted({a for a, _ in loader.graph.leaf_nodes()})}
    try:
        det = MigrationAutodetector(loader.project_state(), ProjectState.from_apps(apps),
                                    NonInteractiveMigrationQuestioner(specified_apps=(), dry_run=True))
        changes = det.changes(graph=loader.graph)
        own, third = {}, {}
        for app, migs in changes.items():
            ops = [op.describe() for mig in migs for op in mig.operations]
            try:
                path = apps.get_app_config(app).path
            except LookupError:
                path = ""
            external = "site-packages" in path or "dist-packages" in path
            (third if external else own)[app] = ops
        out["model_changes_without_migration"] = own
        if third:
            # usually runtime patches (e.g. translated verbose_name) on Django/third-party models
            out["third_party_apps_with_model_changes"] = {k: len(v) for k, v in third.items()}
    except Exception as err:
        out["autodetector_error"] = f"{type(err).__name__}: {err}"
    return out


def mask_urls(text):
    return URL_USERINFO.sub(
        lambda m: f"{m.group(1)}{m.group(2)}:***@" if m.group(2) is not None else f"{m.group(1)}***@", text)


def plain(value, depth=0):
    """JSON-able copy: dicts with str keys, lists, scalars; anything else as its repr."""
    if depth > MAX_DEPTH:
        return repr(value)
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, dict):
        return {str(k): plain(v, depth + 1) for k, v in value.items()}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [plain(v, depth + 1) for v in value]
    try:
        return repr(value)
    except Exception:
        return f"<{type(value).__name__}>"


def mask(key, value):
    """Secret-looking keys at any depth become ***; URL credentials are masked in every string."""
    if value and SECRET.search(key):
        return "***"
    if isinstance(value, dict):
        return {k: mask(k, v) for k, v in value.items()}
    if isinstance(value, list):
        return [mask("", v) for v in value]
    if isinstance(value, str):
        return mask_urls(value)
    return value


def safe_repr(key, value):
    masked = mask(key, plain(value))
    text = json.dumps(masked)
    if len(text) > 400:  # cut after masking, so a cut never splits a secret out of its mask
        return text[:400] + "…"
    return masked


def dump_settings():
    from django.conf import settings

    out = {}
    for key in dir(settings):
        if not key.isupper():
            continue
        val = getattr(settings, key)
        if key == "DATABASES":
            val = {alias: {k: (v if k in ("ENGINE", "NAME", "HOST", "PORT", "USER") else "…")
                           for k, v in cfg.items() if k in ("ENGINE", "NAME", "HOST", "PORT", "USER", "OPTIONS")}
                   for alias, cfg in val.items()}
        out[key] = safe_repr(key, val)
    return out


def dump_commands():
    from django.core.management import get_commands

    return {name: app for name, app in sorted(get_commands().items()) if app != "django.core"}


def dump_admin():
    from django.contrib import admin

    return {model_label(m): dotted(type(ma)) for m, ma in admin.site._registry.items()}


def main():
    # The script's own directory (sys.path[0]) must not shadow the project's packages.
    here = os.path.dirname(os.path.abspath(__file__))
    sys.path[:] = [p for p in sys.path if os.path.abspath(p or ".") != here]
    sys.path.insert(0, os.getcwd())
    import django

    t0 = __import__("time").time()
    setup_error = None
    try:
        django.setup()
    except Exception as err:
        setup_error = f"{type(err).__name__}: {err}"
    if setup_error:
        doc = {"error": setup_error, "trace": traceback.format_exc()[-1500:]}
    else:
        from django.conf import settings

        doc = {
            "django": django.get_version(),
            "python": sys.version.split()[0],
            "settings_module": os.environ.get("DJANGO_SETTINGS_MODULE"),
            "installed_apps": list(settings.INSTALLED_APPS),
            "models": section(dump_models),
            "urls": section(dump_urls),
            "migrations": section(dump_migrations) if os.environ.get("CMT_SKIP_MIGRATIONS") != "1" else {"skipped": True},
            "settings": section(dump_settings),
            "commands": section(dump_commands),
        }
        if "django.contrib.admin" in settings.INSTALLED_APPS:
            doc["admin"] = section(dump_admin)
        doc["seconds"] = round(__import__("time").time() - t0, 2)
    sys.stdout.write("\n" + MARK + json.dumps(doc, default=str) + "\n")
    sys.stdout.flush()


if __name__ == "__main__":
    main()
