#!/usr/bin/env python3
# Copyright (C) 2026 Tornis Desenvolvimento
# SPDX-License-Identifier: AGPL-3.0-only
"""Dedicated ML / coordinating pools and Dashboards sizing on a live
deployment (ADR-077 amendment 4) — the Config tab.

Creates a throwaway hot-only `search` deployment through the API, waits for it
to settle, then drives its Configuration tab:

  cfg_add_ml                  "add" machine learning with its defaults and a
                              CPU typed (2), save: the deployment has an `ml`
                              pool, 1 x 4Gi at CPU 2
  ov_ml_and_dashboards_listed the Overview's node table lists the ML node and
                              the Dashboards pod beside the hot nodes, each
                              with its pool
  cfg_resize_ml_memory        ML memory 6Gi, save: ML runs 6Gi with the CPU
                              that follows it (3), and no hot pod restarted
  cfg_ml_disk_never_shrinks   ML disk 10Gi (from 20Gi): an error, Save disabled
  cfg_dashboards_memory       Dashboards memory 2Gi, save: the deployment
                              reports 2Gi
  cfg_masters_hint            coordinating added with 3 nodes (3 hot + 1 ML +
                              3 > 5, no masters): the hint shows; discarded
  cfg_remove_confirm          remove ML, save: the confirm names the pool
                              that goes
  cfg_remove_ml               ... confirmed: the pool is gone

The deployment is deleted at the end, also on failure.

Usage: config_dedicated_check.py <base_url> [<user> <pw>]
       (or VELOX_SESSION_COOKIE=<cookie> config_dedicated_check.py <base_url>)
Requires the app connected to a real cluster (creates/deletes a CR) and
`kubectl` on KUBECONFIG for the pod restart check.
"""
import json
import os
import subprocess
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


def text_of(page, testid):
    return tid(page, testid).inner_text() if tid(page, testid).count() else ""


def save_and_confirm(page):
    tid(page, "edit-save").click()
    tid(page, "edit-confirm").wait_for(timeout=10000)
    shown = {"restart": text_of(page, "confirm-restart-pools"), "remove": text_of(page, "confirm-remove-pools")}
    tid(page, "edit-confirm").click()
    return shown


def pool(st, name):
    return next((p for p in st.get("pools", []) if p["name"] == name), None)


def hot_uids(name):
    out = subprocess.run(["kubectl", "get", "pods", "-A", "-o", "json"], capture_output=True, text=True, check=True).stdout
    return sorted(p["metadata"]["uid"] for p in json.loads(out)["items"]
                  if p["metadata"]["name"].startswith(f"{name}-nodes-"))


def wait_for(session, name, cond, timeout=900):
    end = time.time() + timeout
    while time.time() < end:
        st = status(session, name)
        if cond(st):
            return st
        time.sleep(15)
    return status(session, name)


def main(page, session, name):
    open_config(page, name)
    tid(page, "cfg-pool-add-ml").click()
    # a CPU typed on the added row is that pool's CPU, not a refusal
    tid(page, "pool-cpu-ml").fill("2")
    save_and_confirm(page)
    time.sleep(5)
    st = wait_settled(session, name)
    ml = pool(st, "ml")
    if not ml or (ml["replicas"], ml["memory"], ml["cpu"]) != (1, "4Gi", "2"):
        return fail("cfg_add_ml", f"ml pool {ml}")
    ok("cfg_add_ml")

    page.goto(f"{base}/deployments/{name}/overview", wait_until="domcontentloaded")
    tid(page, "node-table").wait_for(timeout=60000)
    page.wait_for_timeout(6000)  # one 5 s refresh after the pool joined
    pools = page.locator('[data-testid="node-table"] tbody tr').evaluate_all(
        "rs => rs.map(r => r.getAttribute('data-pool'))")
    if not {"nodes", "ml", "dashboards"} <= set(pools):
        fail("ov_ml_and_dashboards_listed", f"node table pools {pools!r}")
    else:
        ok("ov_ml_and_dashboards_listed")

    before = hot_uids(name)
    open_config(page, name)
    tid(page, "cfg-pool-ml-memory").fill("6Gi")
    save_and_confirm(page)
    time.sleep(5)
    st = wait_settled(session, name)
    ml = pool(st, "ml")
    if (ml["memory"], ml["cpu"]) != ("6Gi", "3") or hot_uids(name) != before:
        fail("cfg_resize_ml_memory", f"ml {ml}, hot pods restarted: {hot_uids(name) != before}")
    else:
        ok("cfg_resize_ml_memory")

    open_config(page, name)
    tid(page, "cfg-pool-ml-disk").fill("10Gi")
    page.wait_for_timeout(300)
    if not tid(page, "edit-save").is_disabled():
        fail("cfg_ml_disk_never_shrinks", "a 10Gi ML disk (from 20Gi) does not block Save")
    else:
        ok("cfg_ml_disk_never_shrinks")

    open_config(page, name)
    tid(page, "cfg-dashboards-memory").fill("2Gi")
    save_and_confirm(page)
    st = wait_for(session, name, lambda s: s.get("dashboards_memory") == "2Gi", 300)
    if st.get("dashboards_memory") != "2Gi":
        fail("cfg_dashboards_memory", f"dashboards_memory {st.get('dashboards_memory')!r}")
    else:
        ok("cfg_dashboards_memory")
    wait_settled(session, name)

    open_config(page, name)
    tid(page, "cfg-pool-add-coord").click()
    tid(page, "cfg-pool-coord-nodes").fill("3")
    page.wait_for_timeout(300)
    if not tid(page, "cfg-masters-hint").is_visible():
        fail("cfg_masters_hint", "3 hot + 1 ML + 3 coordinating shows no masters hint")
    else:
        ok("cfg_masters_hint")
    tid(page, "edit-discard").click()

    open_config(page, name)
    tid(page, "cfg-pool-remove-ml").click()
    shown = save_and_confirm(page)
    if "machine learning" not in shown["remove"].lower():
        fail("cfg_remove_confirm", f"the confirm does not name the removed pool: {shown!r}")
    else:
        ok("cfg_remove_confirm")
    st = wait_for(session, name, lambda s: pool(s, "ml") is None, 600)
    if pool(st, "ml") is not None:
        fail("cfg_remove_ml", f"ml still there: {pool(st, 'ml')}")
    else:
        ok("cfg_remove_ml")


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
        "name": "cfgded", "size": "small", "purpose": "search", "nodes": "", "memory": "",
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
