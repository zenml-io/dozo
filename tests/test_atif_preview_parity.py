"""Read the same live runs through Dozo's HTTP API and stock DuckDB.

Set DOZO_BIN to a debug or release binary, or build .cache/.bin/dozo.
The tests use disposable local stores and never fetch referenced media.
"""

from __future__ import annotations

import json
import os
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any

import duckdb
import httpx
import pytest
from dozo_kitaru_support import (
    ADMIN_TOKEN,
    BASE_MS,
    dozo_binary,
    real_dozo,
    to_jsonl,
    ulid,
)

PROMOTE = ("--promote-attr", "harbor.task_name:string,harbor.trial_id:string,harbor.reward:f64,harbor.passed:bool")


@contextmanager
def server(*args: str) -> Iterator[httpx.Client]:
    binary = dozo_binary()
    if not binary:
        if os.environ.get("DOZO_BIN"):
            pytest.fail("DOZO_BIN must point to an executable")
        pytest.skip("Build .cache/.bin/dozo or set DOZO_BIN for real-server parity")
    with real_dozo(binary, args) as url, httpx.Client(
        base_url=url, headers={"Authorization": f"Bearer {ADMIN_TOKEN}"}, timeout=30
    ) as client:
        yield client


def view(client: httpx.Client) -> duckdb.DuckDBPyConnection:
    sql = client.get("/v1/duckdb/view.sql", params={"source": "local"}).raise_for_status().text
    con = duckdb.connect()
    con.execute(sql)
    return con


def compact_two_runs(client: httpx.Client) -> None:
    report = client.post("/v1/compact").raise_for_status().json()
    assert report["runs_compacted"] == 2 and report["output_runs"] == 1, report


def ingest(client: httpx.Client, rows: list[dict[str, Any]]) -> dict[str, Any]:
    response = client.post("/v1/ingest/atif", content=to_jsonl(rows), headers={"Content-Type": "application/x-ndjson"})
    assert response.is_success, response.text
    return response.json()


def export(client: httpx.Client, ids: list[str]) -> list[dict[str, Any]]:
    response = client.post("/v1/export", json={"format": "atif2", "trace_ids": ids})
    assert response.is_success, response.text
    assert response.headers["content-type"].startswith("application/x-ndjson")
    assert "x-dozo-next-cursor" not in response.headers
    return [json.loads(line) for line in response.content.splitlines()]


def check_search(client: httpx.Client, con: duckdb.DuckDBPyConnection, query: str, where: str) -> None:
    expected = con.execute(
        f"SELECT span_id FROM dozo_spans WHERE {where} ORDER BY start_time_ms DESC, span_id ASC"
    ).fetchall()
    assert expected, f"fixture does not exercise {query}"
    result = client.post("/v1/search", json={"q": query, "limit": 20, "count": "exact"}).raise_for_status().json()
    assert result["count_is_exact"] and result["total_matches"] == len(expected), query
    assert [row["span_id"] for row in result["hits"]] == [row[0] for row in expected[:20]], query


def timestamp(n: int) -> str:
    return f"2026-12-03T22:15:{n:02d}Z"


def document() -> list[dict[str, Any]]:
    return [
        {"type": "meta", "meta": {"schema_version": "ATIF-v2.0", "document_type": "trajectories"}},
        {"type": "session", "session_id": "job", "session": {"title": "保存"}},
        {"type": "trajectory", "trajectory_id": "main", "session_id": "job",
         "trajectory": {"agent": {"name": "planner"}, "step_count": 2, "start_time": timestamp(0)}},
        {"type": "step", "trajectory_id": "main", "step": {
            "step_id": 1, "source": "user", "start_time": timestamp(1),
            "content": [{"type": "text", "text": "old context " * 17000 + "save notes 📝"}]}},
        {"type": "step", "trajectory_id": "main", "step": {
            "step_id": 2, "source": "agent", "start_time": timestamp(2),
            "content": [{"type": "reasoning", "reasoning": {"text": "ask helper", "signature": "signed"}},
                        {"type": "image", "source": {"media_type": "image/png", "uri": "file:///unavailable.png"}},
                        {"type": "action", "action_id": "save"}, {"type": "action", "action_id": "delegate"}],
            "actions": [{"action_id": "save", "name": "write_file", "start_time": timestamp(3),
                         "arguments": {"path": "notes.md"}, "error": {"message": "read-only"}},
                        {"action_id": "delegate", "name": "subagent", "start_time": timestamp(4),
                         "output": [{"type": "text", "text": "done"}]}],
            "extensions": {"org.example.fields": {f"field{i}": i for i in range(90)}}}},
        {"type": "trajectory", "trajectory_id": "worker", "session_id": "job",
         "trajectory": {"agent": {"name": "helper"}, "parent_reason": "subagent", "parent_trajectory_id": "main",
                        "parent_step_id": 2, "parent_action_id": "delegate", "start_time": timestamp(5)}},
        {"type": "step", "trajectory_id": "worker", "step": {
            "step_id": 1, "source": "agent", "start_time": timestamp(6), "content": [{"type": "text", "text": "done"}]}},
        {"type": "extension", "trajectory_id": "worker",
         "extension": {"namespace": "org.example.audit", "data": {"details": [False, 23, "é"]}}},
    ]


def test_harbor_outcome_and_subagent_round_trip() -> None:
    rows = document()
    outcome = {"id": "trial7", "task_name": "notes", "config": {"env": {"API_KEY": "PRIVATE"}},
               "verifier_result": {"rewards": {"reward": 0.75, "speed": 0.6}, "passed": True,
                                   "checks": [{"name": "format", "Authorization": "PRIVATE"}]}}
    with server(*PROMOTE) as client:
        response = client.post("/v1/ingest/atif", json={"trajectories": [{"records": rows, "harbor_result": outcome}]})
        assert response.is_success, response.text
        ids = response.json()["trace_ids"]
        assert set(ids) == {"main", "worker"}
        with view(client) as con:
            assert con.execute("SELECT thread_id, trace_count, span_count FROM dozo_threads").fetchall() == [("job", 2, 7)]
            assert con.execute("""
                SELECT DISTINCT "attr.harbor.task_name", "attr.harbor.trial_id", "attr.harbor.reward", "attr.harbor.passed"
                FROM dozo_spans
            """).fetchall() == [("notes", "trial7", 0.75, True)]
            roots = con.execute("""
                SELECT trace_id, span_id, parent_span_id, attributes_json FROM dozo_spans WHERE span_type = 'agent'
            """).fetchall()
            by_trace = {tid: (span, parent, json.loads(attrs)) for tid, span, parent, attrs in roots}
            assert by_trace[ids["worker"]][1] == by_trace[ids["main"]][0]
            assert by_trace[ids["worker"]][2]["atif"]["parent_trajectory_id"] == "main"
            assert by_trace[ids["main"]][2]["harbor"]["verifier_result"] == {
                "rewards": {"reward": 0.75, "speed": 0.6}, "passed": True, "checks": [{"name": "format"}]}
            assert con.execute("SELECT count(*) FROM dozo_spans WHERE attributes_json LIKE '%PRIVATE%'").fetchone() == (0,)
            attrs = con.execute("SELECT attributes_json FROM dozo_spans WHERE trace_id = ? AND span_type = 'llm'",
                                [ids["main"]]).fetchone()[0]
            atif = json.loads(attrs)["atif"]
            assert atif["reasoning_content"] == "ask helper"
            assert atif["media_refs"] == [rows[4]["step"]["content"][1]["source"]]
            assert atif["extensions"] == rows[4]["step"]["extensions"]
            check_search(client, con, "attr.harbor.trial_id:trial7 AND attr.harbor.reward:>0.5",
                         '"attr.harbor.trial_id" = \'trial7\' AND "attr.harbor.reward" > 0.5')
            check_search(client, con, "attr.atif.parent_trajectory_id:main",
                         "json_extract_string(attributes_json, '$.atif.parent_trajectory_id') = 'main'")
        saved = export(client, list(ids.values()))
        assert saved[1:] == rows[1:]
        assert "PRIVATE" not in json.dumps(saved)
    # A fresh store has no previous wire data and no promotion configuration.
    with server() as clone:
        assert ingest(clone, saved)["trace_ids"] == ids
        assert export(clone, list(ids)) == saved
        with view(clone) as con:
            assert con.execute("""
                SELECT DISTINCT "attr.harbor.task_name", "attr.harbor.trial_id", "attr.harbor.reward", "attr.harbor.passed"
                FROM dozo_spans
            """).fetchall() == [("notes", "trial7", 0.75, True)]
            check_search(clone, con, "attr.harbor.passed:true AND attr.harbor.reward:>0.5",
                         "json_extract_string(attributes_json, '$.harbor.passed') = 'true' "
                         "AND CAST(json_extract(attributes_json, '$.harbor.reward') AS DOUBLE) > 0.5")
        # A non-Harbor run shares the view, then the same compacted file.
        ingest(clone, [rows[0], {"type": "trajectory", "trajectory_id": "unscored",
                                 "trajectory": {"agent": {"name": "ordinary"}}}])
        for merge in (False, True):
            if merge:
                compact_two_runs(clone)
            with view(clone) as con:
                assert con.execute("""
                    SELECT count(*), count("attr.harbor.reward"), sum("attr.harbor.reward")
                    FROM dozo_spans
                """).fetchone() == (8, 7, 5.25)
            assert export(clone, list(ids)) == saved
    with server("--promote-attr", "atif.step_id:i64") as custom:
        ingest(custom, saved)
        with view(custom) as con:
            columns = {r[0] for r in con.execute("DESCRIBE dozo_spans").fetchall()}
            assert "attr.atif.step_id" in columns and "attr.harbor.reward" not in columns
            check_search(custom, con, "attr.harbor.reward:>0.5",
                         "CAST(json_extract(attributes_json, '$.harbor.reward') AS DOUBLE) > 0.5")


def anchors(rows: list[dict[str, Any]]) -> list[tuple[int, str]]:
    return [(row["step"], row["span_id"]) for row in rows]


@pytest.mark.parametrize("cursor", ["", None])
def test_paged_export_preserves_records_and_scopes_extensions(cursor: str | None) -> None:
    rows = document()
    with server() as client:
        ingest(client, rows)
        for trajectory in ("main", "worker"):
            query: dict[str, Any] = {"format": "atif2", "trace_ids": ["main", "worker"], "limit": 1}
            if cursor is not None:
                query["cursor"] = cursor
            page = client.post("/v1/export", json=query).raise_for_status()
            expected = [r for r in rows if r.get("trajectory_id", trajectory) == trajectory]
            assert [json.loads(line) for line in page.content.splitlines()] == expected
            cursor = page.headers.get("x-dozo-next-cursor")
            assert bool(cursor) == (trajectory == "main")


def preview(client: httpx.Client, tid: str, *, mcp: bool) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    params: dict[str, Any] = {"max_bytes": 1024}
    while True:
        if mcp:
            rpc = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": "dozo_preview_trace", "arguments": {"trace_id": tid, **params}}}
            result = client.post("/mcp", json=rpc).raise_for_status().json()["result"]
            assert not result["isError"], result
            body = result["content"][0]["text"].encode()
        else:
            body = client.get(f"/v1/traces/{tid}", params={"view": "preview", **params}).raise_for_status().content
        assert len(body) <= params["max_bytes"]
        page = json.loads(body)
        assert page["trace_id"] == tid and page["steps_provisional"]
        assert page["spans"] and len(page["spans"]) < page["total_spans"]
        rows.extend(page["spans"])
        assert len(rows) <= page["total_spans"]
        if not page["truncated"]:
            assert len(rows) == page["total_spans"] and not page.get("next_cursor")
            return rows
        params["cursor"] = page["next_cursor"]


def test_preview_trace_diff_and_pattern_share_duckdb_span_ids() -> None:
    with server() as client:
        records = document()
        ids = ingest(client, records)["trace_ids"]
        tid = ids["main"]
        assert export(client, list(ids)) == records
        # The fixture has distinct start times so DuckDB can number both traces independently.
        with view(client) as con:
            expected = {
                name: con.execute("""
                    SELECT row_number() OVER (ORDER BY start_time_ms), span_id, span_type, tool_name, status
                    FROM dozo_spans WHERE trace_id = ? ORDER BY 1
                """, [trace_id]).fetchall()
                for name, trace_id in ids.items()
            }
        main = [row[:2] for row in expected["main"]]
        worker = [row[:2] for row in expected["worker"]]
        summaries = preview(client, tid, mcp=False)
        assert summaries == preview(client, tid, mcp=True)
        actual = [(r["step"], r["span_id"], r["span_type"], r["tool_name"], r["status"]) for r in summaries]
        assert actual == expected["main"]
        assert summaries[1]["clipped"] and summaries[1]["snippet"].endswith("save notes 📝")
        assert summaries[2]["role"] == "agent" and not summaries[2]["markers"]
        assert set(summaries[3]["markers"]) == {"write", "error", "missing_evidence"}
        assert not summaries[4]["markers"]
        for detail in (False, True):
            raw = client.get(f"/v1/traces/{tid}", params={"detail": detail}).raise_for_status().content
            trace = [json.loads(line) for line in raw.splitlines()]
            assert anchors(trace) == main
        diff = client.post("/v1/traces/diff", json={"trace_a": tid, "trace_b": ids["worker"], "align": True})
        comparison = diff.raise_for_status().json()
        assert anchors(comparison["steps_a"]) == main
        assert anchors(comparison["steps_b"]) == worker
        pattern = {"sequence": [{"step": {"tool_name": "write_file"}}, {"step": {"tool_name": "subagent"}}]}
        result = client.post("/v1/traces/query", json={"step_pattern": pattern}).raise_for_status().json()
        assert [hit["trace_id"] for hit in result["hits"]] == [tid]
        assert anchors(result["hits"][0]["step_match"]["steps"]) == main[3:5]


def event(n: int, **payload: Any) -> dict[str, Any]:
    return {"type": "event", "session_id": "job", "trajectory_id": "live",
            "event": {"event_id": f"e{n}", "timestamp": timestamp(n), **payload}}


def test_streamed_actions_and_retries_have_one_winner_before_and_after_compaction() -> None:
    header = {"type": "meta", "meta": {"schema_version": "ATIF-v2.0", "document_type": "events"}}
    start = [
        header,
        event(0, trajectory={"agent": {"name": "editor"}}),
        event(1, response_id="r", step={"source": "agent", "content": [{"text": "saving "}]}),
        event(2, response_id="r", step={"source": "agent", "content": [{"text": "notes"}, {"action_id": "a"}],
                                        "actions": [{"action_id": "a", "name": "write_file",
                                                     "arguments": {"path": "notes.md"}}]}),
    ]
    reply = event(3, action={"action_id": "a", "output": [{"text": "acknowledged"}]})
    with server() as client:
        tid = ingest(client, start)["trace_ids"]["live"]
        with view(client) as con:
            old_ids = con.execute("SELECT span_id FROM dozo_spans ORDER BY span_id").fetchall()
            assert len(old_ids) == 3
            tool = con.execute("SELECT span_id, tool_io_text FROM dozo_spans WHERE span_type = 'tool'").fetchall()
            assert len(tool) == 1 and "output" not in json.loads(tool[0][1])
        ingest(client, [reply])
        assert ingest(client, [reply])["spans_accepted"] == 0
        assert ingest(client, [*start, reply])["spans_accepted"] == 0
        before = export(client, [tid])
        step, = [r["step"] for r in before if r["type"] == "step"]
        assert step["event_ids"] == ["e1", "e2"]
        assert step["content"][0] == {"type": "text", "text": "saving notes"}
        assert step["actions"][0]["event_ids"] == ["e2", "e3"]
        assert step["actions"][0]["output"] == [{"type": "text", "text": "acknowledged"}]
        for compact in (False, True):
            if compact:
                compact_two_runs(client)
            assert export(client, ["live"]) == before
            with view(client) as con:
                assert con.execute("SELECT span_id FROM dozo_spans ORDER BY span_id").fetchall() == old_ids
                updated = con.execute("SELECT span_id, tool_io_text FROM dozo_spans WHERE span_type = 'tool'").fetchall()
                assert len(updated) == 1 and updated[0][0] == tool[0][0]
                assert json.loads(updated[0][1])["output"] == step["actions"][0]["output"]
                check_search(client, con, "tool:acknowledged", "contains(tool_io_text, 'acknowledged')")


def test_growing_prompt_search_and_parquet_text_survive_compaction() -> None:
    history = "Plan 📝\n" + " ".join(f"schema_{i}" for i in range(300)) + "\n"
    prompts = {}
    spans = []
    suffixes = (r"charge_amount \nBilling", r"charge_amount_pending \\nBilling",
                r"charge_amountX \nBilling", r"server_deadlock_7 \\nBilling", r"charge_amount \\nBilling")
    for i in range(20 * len(suffixes)):
        # Adjacent prompts share whole turns, partial identifiers and escaped
        # line endings. A literal double backslash leaves 'nBilling' intact.
        turn, branch = divmod(i, len(suffixes))
        if not branch:
            history += f"turn{turn} closed "
        span_id = ulid(2, i)
        prompts[span_id] = history + suffixes[branch]
        spans.append({"trace_id": ulid(1, 0), "thread_id": "conversation", "turn_index": i, "span_id": span_id,
                      "agent": "planner", "span_type": "llm", "name": "chat", "status": "ok",
                      "start_time_ms": BASE_MS + i, "end_time_ms": BASE_MS + i + 1,
                      "arrival_time_ms": BASE_MS + 100, "input_tokens": 0, "output_tokens": 0,
                      "cost_usd": 0, "prompt": prompts[span_id]})
    with server() as client:
        for batch in (spans[::2], spans[1::2]):
            client.post("/v1/ingest", json={"spans": batch}).raise_for_status()
        for compact in (False, True):
            if compact:
                compact_two_runs(client)
            with view(client) as con:
                stored = con.execute("SELECT span_id, prompt FROM dozo_spans ORDER BY start_time_ms").fetchall()
                assert stored == list(prompts.items())
                for q, where in [
                    ("prompt:schema_29", "contains(prompt, ' schema_29 ')"),
                    ("prompt:charge_amount", "contains(prompt, ' charge_amount ')"),
                    ("prompt:charge_am*", "contains(prompt, ' charge_am')"),
                    ("prompt:*deadlock*", "contains(prompt, 'deadlock')"),
                    ('prompt:"turn7 closed turn8"', "contains(prompt, 'turn7 closed turn8')"),
                    ("prompt:turn7 AND NOT prompt:turn17", "contains(prompt, 'turn7 ') AND NOT contains(prompt, 'turn17 ')"),
                    ("prompt:billing", r"ends_with(prompt, ' \nBilling')"),
                    ("prompt:nbilling", r"ends_with(prompt, ' \\nBilling')"),
                ]:
                    check_search(client, con, q, where)
