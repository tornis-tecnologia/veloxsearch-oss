#!/usr/bin/env python3
# Copyright (C) 2026 Tornis Desenvolvimento
# SPDX-License-Identifier: AGPL-3.0-only
"""CPU per pool on a live deployment (ADR-077 amendment 3) — the Config tab.

Creates a throwaway hot-only `search` deployment through the API, waits for it
to settle, then drives its Configuration tab:

  cfg_pools_listed            the resources table lists `nodes` and Dashboards
                              with the CPU the CR carries
  cfg_cpu_follows_preset      size -> large, CPU untouched: hot follows the
                              preset (1, limit 2); discard puts it back
  cfg_cpu_save_one_pool       Dashboards 300m, save: the confirm names only
                              Dashboards; the deployment then carries 300m/600m
                              and `nodes` keeps its CPU
  cfg_noop_save_restarts_nothing
                              an extra-settings-only save leaves every pool's
                              CPU as it was

The deployment is deleted at the end, also on failure.

Usage: config_cpu_check.py <base_url> [<user> <pw>]
       (or VELOX_SESSION_COOKIE=<cookie> config_cpu_check.py <base_url>)
Requires the app connected to a real cluster (creates/deletes a CR).
"""
import json
import os
import sys
import time
import urllib.request

from playwright.sync_api import sync_playwright

base = sys.argv[1].rstrip("/") if len(sys.argv) > 1 else sys.exit(__doc__)
user, pw = (sys.argv[2], sys.argv[3]) if len(sys.argv) > 3 else (None, None)
cookie = os.environ.get("VELOX_SESSION_COOKIE")
if not cookie and not (user and pw):
    sys.exit(__doc__)

failures = []


def fail(name, msg):
    failures.append(f"{name}: {msg}")
    print(f"FAIL {name}: {msg}")


def ok(name):
    print(f"ok   {name}")


def api(path, body=None, session=None):
    req = urllib.request.Request(
        f"{base}/api/{path}",
        data=None if body is None else json.dumps(body).encode(),
        headers={"content-type": "application/json", "cookie": f"velox_session={session}"},
        method="GET" if body is None else "POST",
    )
    with urllib.request.urlopen(req, timeout=120) as r:
        raw = r.read()
        return json.loads(raw) if raw else None


def status(session, name):
    for d in api("list_deployments", session=session):
        if d["name"] == name:
            return d
    raise AssertionError(f"{name} is not listed")


def cpu_of(st, pool):
    if pool == "dashboards":
        return (st["dashboards_cpu"], st["dashboards_cpu_limit"])
    p = next(p for p in st["pools"] if p["name"] == pool)
    return (p["cpu"], p["cpu_limit"])


def wait_settled(session, name, timeout=1500):
    end = time.time() + timeout
    while time.time() < end:
        st = status(session, name)
        if (st.get("activity") or {}).get("settled"):
            return st
        time.sleep(15)
    raise AssertionError(f"{name} did not settle in {timeout}s")


def tid(page, t):
    return page.locator(f'[data-testid="{t}"]')


def open_config(page, name):
    page.goto(f"{base}/deployments/{name}/config", wait_until="domcontentloaded")
    tid(page, "cfg-pools").wait_for(timeout=60000)
    tid(page, "pool-cpu-nodes").wait_for(timeout=30000)


def save_and_confirm(page):
    tid(page, "edit-save").click()
    tid(page, "edit-confirm").wait_for(timeout=10000)
    pools = tid(page, "confirm-restart-pools").inner_text() if tid(page, "confirm-restart-pools").count() else ""
    tid(page, "edit-confirm").click()
    return pools


def main(page, session, name):
    open_config(page, name)
    st = status(session, name)
    hot, dash = cpu_of(st, "nodes"), cpu_of(st, "dashboards")
    shown = tid(page, "pool-cpu-nodes").input_value(), tid(page, "pool-cpu-dashboards").input_value()
    if shown != (hot[0], dash[0]) or not hot[0] or not dash[0]:
        fail("cfg_pools_listed", f"shown {shown}, CR nodes {hot} dashboards {dash}")
    else:
        ok("cfg_pools_listed")

    page.select_option("#cfg-size", "large")
    got = tid(page, "pool-cpu-nodes").input_value(), tid(page, "pool-cpu-limit-nodes").inner_text()
    if got[0] != "1" or "2" not in got[1]:
        fail("cfg_cpu_follows_preset", f"after large: {got}")
    else:
        tid(page, "edit-discard").click()
        if tid(page, "pool-cpu-nodes").input_value() != hot[0]:
            fail("cfg_cpu_follows_preset", "discard did not put the CPU back")
        else:
            ok("cfg_cpu_follows_preset")

    # The fit holds for the CPU the form follows, not only a typed one
    # (ADR-077 amendment 3): one server with 300m free, so large's 1 vCPU × 3
    # hot pods cannot fit even with the old 500m pods given back.
    def small_server(route):
        data = route.fetch().json()
        data["rooms"] = [{"name": "s0", "cpu_millis": 300, "mem_bytes": 64 << 30}]
        route.fulfill(status=200, content_type="application/json", body=json.dumps(data))
    page.route("**/api/cluster_capacity", small_server)
    open_config(page, name)
    try:
        tid(page, "fit-room").first.wait_for(timeout=15000)
        if "10%" not in tid(page, "fit-room").inner_text():
            fail("cfg_room_shown", f"room line {tid(page, 'fit-room').inner_text()!r}")
        else:
            ok("cfg_room_shown")
    except Exception:
        fail("cfg_room_shown", "no free-room line")
    page.select_option("#cfg-size", "large")
    try:
        tid(page, "fit-err").first.wait_for(timeout=15000)
        if not tid(page, "edit-save").is_disabled():
            fail("cfg_fit_on_follow", "a followed 1 vCPU that does not fit does not block Save")
        else:
            ok("cfg_fit_on_follow")
    except Exception:
        fail("cfg_fit_on_follow", "no fit error for a followed 1 vCPU")
    page.unroute("**/api/cluster_capacity")
    open_config(page, name)

    tid(page, "pool-cpu-dashboards").fill("300m")
    named = save_and_confirm(page)
    if "Dashboards" not in named or "nodes" in named.lower().replace("dashboards", ""):
        fail("cfg_cpu_save_one_pool", f"confirm names {named!r}")
    time.sleep(5)
    st = wait_settled(session, name)
    if cpu_of(st, "dashboards") != ("300m", "600m") or cpu_of(st, "nodes") != hot:
        fail("cfg_cpu_save_one_pool", f"dashboards {cpu_of(st, 'dashboards')} nodes {cpu_of(st, 'nodes')}")
    else:
        ok("cfg_cpu_save_one_pool")

    open_config(page, name)
    tid(page, "cfg-advanced").locator("button.btn-link").first.click()
    page.fill("#cfg-extra", "indices.query.bool.max_clause_count: 2048")
    named = save_and_confirm(page)
    time.sleep(5)
    st = status(session, name)
    if cpu_of(st, "nodes") != hot or cpu_of(st, "dashboards") != ("300m", "600m") or named:
        fail("cfg_noop_save_restarts_nothing", f"nodes {cpu_of(st, 'nodes')} dashboards {cpu_of(st, 'dashboards')} confirm {named!r}")
    else:
        ok("cfg_noop_save_restarts_nothing")


with sync_playwright() as p:
    b = p.chromium.launch()
    ctx = b.new_context(ignore_https_errors=True)
    ctx.add_init_script(
        "document.addEventListener('DOMContentLoaded',()=>{const s=document.createElement('style');"
        "s.textContent='[data-testid=alert-tray]{display:none!important}';document.head.appendChild(s);});")
    page = ctx.new_page()
    if cookie:
        ctx.add_cookies([{"name": "velox_session", "value": cookie, "url": base}])
        session = cookie
    else:
        page.goto(base, wait_until="domcontentloaded")
        page.wait_for_selector('input[name="username"]', timeout=20000)
        page.fill('input[name="username"]', user)
        page.fill('input[name="password"]', pw)
        page.click('button[type="submit"]')
        page.wait_for_selector('[data-testid="nav-deployments"]', timeout=60000)
        session = next(c["value"] for c in ctx.cookies() if c["name"] == "velox_session")

    name = api("create_cluster", {
        "name": "cfgcpu", "size": "small", "purpose": "search", "nodes": "", "memory": "",
        "disk": "", "config": "", "monitors": "",
    }, session)
    print(f"created {name}")
    try:
        wait_settled(session, name)
        main(page, session, name)
    except Exception as e:  # a missing hook is a failure, not a crash
        fail("check", str(e).splitlines()[0])
    finally:
        try:
            api("delete_cluster", {"name": name}, session)
            print(f"deleted {name}")
        except Exception as e:
            print(f"could not delete {name}: {e}")
        b.close()

if failures:
    print(f"{len(failures)} failure(s)")
    sys.exit(1)
print("PASS")
