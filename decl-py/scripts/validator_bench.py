"""Same Stage 2 validator benchmark workloads as the TypeScript and Rust drivers."""

from __future__ import annotations

import importlib
import json
import os
import statistics
import sys
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

repo = Path(os.environ.get("DECL_BENCH_REPO", ".")).resolve()
sys.path.insert(0, str(repo / "decl-py/src"))

core = importlib.import_module("decl.core")
Assert = core.Assert
Diagnostic = core.Diagnostic
Type = core.Type
TypeCompiler = core.TypeCompiler
When = core.When
ctx = core.ctx
std = core.std
tpl = core.tpl


def build_moltar_schema(*, open_rec: bool) -> Any:
    suffix = "Open" if open_rec else "Strict"
    endpoint = Type.Union(
        [
            Type.Object(
                {
                    "kind": Type.Literal("http"),
                    "port": Type.Integer(minimum=1, maximum=65535),
                },
                name=f"Http{suffix}",
                additional_properties=open_rec,
            ),
            Type.Object(
                {
                    "kind": Type.Literal("grpc"),
                    "socket": Type.String(pattern="^[a-z0-9_./-]+$"),
                },
                name=f"Grpc{suffix}",
                additional_properties=open_rec,
            ),
        ]
    )
    deeply_nested = Type.Object(
        {
            "foo": Type.String(),
            "num": Type.Number(),
            "bool": Type.Boolean(),
            "tags": Type.Array(Type.String(), min_items=1),
            "endpoint": endpoint,
        },
        name=f"Deep{suffix}",
        additional_properties=open_rec,
    )
    fixture = Type.Object(
        {
            "number": Type.Number(),
            "negNumber": Type.Number(),
            "maxNumber": Type.Number(),
            "string": Type.String(),
            "longString": Type.String(),
            "boolean": Type.Boolean(),
            "deeplyNested": deeply_nested,
        },
        name=f"Fixture{suffix}",
        additional_properties=open_rec,
    )
    return TypeCompiler.compile(fixture)


def build_service_graph_schema() -> Any:
    link_ref = Type.RefType("Link")
    unused_warn = Diagnostic(
        "unused_service",
        [("host", Type.String())],
        severity="warn",
        message=lambda host: tpl("service ", host, " has zero inbound links"),
    )
    service = Type.Object(
        {
            "host": Type.String(),
            "port": Type.Integer(minimum=1, maximum=65535),
            "tls": Type.Default(Type.Boolean(), False),
        },
        lambda s: {
            "derived": {
                "url": (
                    Type.String(),
                    s.tls.if_then_else(
                        tpl("https://", s.host, ":", s.port),
                        tpl("http://", s.host, ":", s.port),
                    ),
                ),
            },
            "asserts": [
                Assert(
                    "referenced",
                    std.array.count(ctx.referrers(link_ref, "target")).ge(1),
                    diag=unused_warn(s.host),
                ),
            ],
            "when": [
                When(
                    s.tls.eq(True),
                    [
                        Assert(
                            "tls_port",
                            s.port.ne(80),
                            message="TLS service must not listen on plaintext port 80",
                        ),
                    ],
                ),
            ],
        },
        name="Service",
    )
    link = Type.Object(
        {
            "source": Type.Ref(service),
            "target": Type.Ref(service),
        },
        lambda s: {
            "asserts": [
                Assert("no_self_loop", s.source.ne(s.target), message="self-loop disallowed"),
            ],
        },
        name="Link",
    )
    topology = Type.Object(
        {
            "services": Type.Map(Type.String(), service),
            "links": Type.Array(link),
        },
        name="Topology",
    )
    return TypeCompiler.compile(topology, diagnostics=[unused_warn])


def make_moltar_items(count: int, *, extra: bool, bad: bool) -> list[dict[str, Any]]:
    items: list[dict[str, Any]] = []
    for i in range(count):
        if i % 2 == 0:
            endpoint: dict[str, Any] = {"kind": "http", "port": 8000 + (i % 1000)}
        else:
            endpoint = {"kind": "grpc", "socket": f"unix/svc-{i}.sock"}
        deep: dict[str, Any] = {
            "foo": f"bar-{i}",
            "num": f"bad-{i}" if bad else 0.5 + (i % 5) * 0.25,
            "bool": i % 2 == 0,
            "tags": ["prod", f"tier-{i % 4}"],
            "endpoint": endpoint,
        }
        if extra:
            deep["extraNested"] = i + 1
        item: dict[str, Any] = {
            "number": 1.25 + (i % 7) * 0.25,
            "negNumber": -3.5 - (i % 3) * 0.5,
            "maxNumber": 99.75,
            "string": f"alpha-{i}",
            "longString": "omega-long-payload-value",
            "boolean": i % 3 != 0,
            "deeplyNested": deep,
        }
        if extra:
            item["extraRoot"] = f"keep-{i}"
        items.append(item)
    return items


def make_service_graph_items(count: int) -> tuple[list[dict[str, Any]], int, int]:
    docs: list[dict[str, Any]] = []
    expected_ok = 0
    expected_warnings = 0
    for i in range(count):
        kind = i % 4
        if kind == 0:
            expected_ok += 1
            docs.append(
                {
                    "services": {
                        "api": {"host": f"api-{i}.local", "port": 8443, "tls": True},
                        "auth": {"host": f"auth-{i}.local", "port": 8444, "tls": True},
                        "db": {"host": f"db-{i}.local", "port": 5432},
                    },
                    "links": [
                        {"source": '$.services["api"]', "target": '$.services["auth"]'},
                        {"source": '$.services["auth"]', "target": '$.services["db"]'},
                        {"source": '$.services["db"]', "target": '$.services["api"]'},
                    ],
                }
            )
        elif kind == 1:
            expected_ok += 1
            expected_warnings += 1
            docs.append(
                {
                    "services": {
                        "api": {"host": f"api-{i}.local", "port": 8080},
                        "db": {"host": f"db-{i}.local", "port": 5432},
                    },
                    "links": [{"source": '$.services["api"]', "target": '$.services["db"]'}],
                }
            )
        elif kind == 2:
            docs.append(
                {
                    "services": {
                        "api": {"host": f"api-{i}.local", "port": 80, "tls": True},
                        "db": {"host": f"db-{i}.local", "port": 5432},
                    },
                    "links": [
                        {"source": '$.services["api"]', "target": '$.services["db"]'},
                        {"source": '$.services["db"]', "target": '$.services["api"]'},
                    ],
                }
            )
        else:
            expected_ok += 1
            docs.append(
                {
                    "services": {
                        "api": {"host": f"api-{i}.local", "port": 8080},
                        "db": {"host": f"db-{i}.local", "port": 5432},
                    },
                    "links": [
                        {"source": '$.services["api"]', "target": '$.services["db"]'},
                        {"source": '$.services["db"]', "target": '$.services["api"]'},
                        {"source": '$.services["api"]', "target": '$.services["db"]'},
                    ],
                }
            )
    return docs, expected_ok, expected_warnings


def measure(
    suite: str,
    mode: str,
    size: int,
    items: int,
    warmups: int,
    samples: int,
    fn: Callable[[], None],
) -> dict[str, Any]:
    times: list[float] = []
    for i in range(warmups + samples):
        start = time.perf_counter()
        fn()
        elapsed = (time.perf_counter() - start) * 1000.0
        if i >= warmups:
            times.append(elapsed)
    median_ms = statistics.median(times)
    return {
        "suite": suite,
        "mode": mode,
        "size": size,
        "items": items,
        "samples_ms": times,
        "median_ms": median_ms,
        "per_item_us": (median_ms * 1000.0) / items,
        "items_per_sec": (items * 1000.0) / median_ms,
    }


def main() -> None:
    cfg_arg = sys.argv[1] if len(sys.argv) > 1 else str(repo / "tests/benchmarks/validator.json")
    config = json.loads(Path(cfg_arg).read_text(encoding="utf-8"))
    warmups: int = config["warmups"]
    samples: int = config["samples"]

    loose = build_moltar_schema(open_rec=True)
    strict = build_moltar_schema(open_rec=False)
    sg = build_service_graph_schema()
    assert loose.is_pure_structural is True
    assert strict.is_pure_structural is True
    assert sg.is_pure_structural is False

    rows: list[dict[str, Any]] = []
    for size in config["sizes"]:
        valid_items = make_moltar_items(size, extra=False, bad=False)
        extra_items = make_moltar_items(size, extra=True, bad=False)
        bad_items = make_moltar_items(size, extra=False, bad=True)

        def run_assert_loose(items: list[dict[str, Any]] = extra_items, n: int = size) -> None:
            ok = sum(1 for it in items if loose.check(it))
            assert ok == n

        def run_assert_strict(items: list[dict[str, Any]] = valid_items, n: int = size) -> None:
            ok = sum(1 for it in items if strict.check(it))
            assert ok == n

        def run_parse_open_auto(items: list[dict[str, Any]] = extra_items, n: int = size) -> None:
            ok = sum(1 for it in items if loose.safe_parse(it)["ok"])
            assert ok == n

        def run_parse_strict_auto(items: list[dict[str, Any]] = valid_items, n: int = size) -> None:
            ok = sum(1 for it in items if strict.safe_parse(it)["ok"])
            assert ok == n

        def run_parse_strict_core(items: list[dict[str, Any]] = valid_items, n: int = size) -> None:
            ok = sum(1 for it in items if strict.safe_parse(it, engine_mode="core")["ok"])
            assert ok == n

        def run_invalid_strict_auto(items: list[dict[str, Any]] = bad_items, n: int = size) -> None:
            bad = 0
            for it in items:
                r = strict.safe_parse(it)
                if (
                    not r["ok"]
                    and r["issues"]
                    and r["issues"][0].get("code") == "E4001"
                    and r["issues"][0].get("decl_path") == "$.deeplyNested.num"
                ):
                    bad += 1
            assert bad == n

        rows.append(
            measure(
                "moltar_structural", "assert_loose", size, size, warmups, samples, run_assert_loose
            )
        )
        rows.append(
            measure(
                "moltar_structural",
                "assert_strict",
                size,
                size,
                warmups,
                samples,
                run_assert_strict,
            )
        )
        rows.append(
            measure(
                "moltar_structural",
                "parse_open_auto",
                size,
                size,
                warmups,
                samples,
                run_parse_open_auto,
            )
        )
        rows.append(
            measure(
                "moltar_structural",
                "parse_strict_auto",
                size,
                size,
                warmups,
                samples,
                run_parse_strict_auto,
            )
        )
        rows.append(
            measure(
                "moltar_structural",
                "parse_strict_core",
                size,
                size,
                warmups,
                samples,
                run_parse_strict_core,
            )
        )
        rows.append(
            measure(
                "moltar_structural",
                "invalid_strict_auto",
                size,
                size,
                warmups,
                samples,
                run_invalid_strict_auto,
            )
        )

        sg_items = min(size, 200)
        sg_docs, expected_ok, expected_warnings = make_service_graph_items(sg_items)

        def run_sg_cached(
            docs: list[dict[str, Any]] = sg_docs,
            exp_ok: int = expected_ok,
            exp_warn: int = expected_warnings,
        ) -> None:
            ok = 0
            warns = 0
            for doc in docs:
                r = sg.safe_parse(doc)
                if r["ok"]:
                    ok += 1
                warns += len(r["warnings"])
            assert ok == exp_ok and warns == exp_warn

        def run_sg_uncached(
            docs: list[dict[str, Any]] = sg_docs,
            exp_ok: int = expected_ok,
            exp_warn: int = expected_warnings,
        ) -> None:
            ok = 0
            warns = 0
            for doc in docs:
                compiled = build_service_graph_schema()
                r = compiled.safe_parse(doc)
                if r["ok"]:
                    ok += 1
                warns += len(r["warnings"])
            assert ok == exp_ok and warns == exp_warn

        rows.append(
            measure(
                "service_graph",
                "cached_compile",
                size,
                sg_items,
                warmups,
                samples,
                run_sg_cached,
            )
        )
        rows.append(
            measure(
                "service_graph",
                "uncached_compile",
                size,
                sg_items,
                warmups,
                samples,
                run_sg_uncached,
            )
        )

    print(json.dumps(rows))


if __name__ == "__main__":
    main()
