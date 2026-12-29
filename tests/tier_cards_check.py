#!/usr/bin/env python3
# Copyright (C) 2026 Tornis Desenvolvimento
# SPDX-License-Identifier: AGPL-3.0-only
"""Tier cards on the create wizard's size step (ADR-077 amendment 1).

Drives the wizard and inspects the `create_cluster` request body. The request
is intercepted and answered with a fake name, so NOTHING is created: the check
is safe against any console, and it asserts exactly what the server would be
asked for.

  - the default path (Next on every step) sends today's body, byte for byte:
    nodes "", tiers null, size "small" — observability and search alike;
  - search shows the hot card only (no add buttons);
  - adding warm shows its days and hot's, and the first step's retention
    becomes the lifecycle total, disabled;
  - adding cold then removing warm sends cold alone, with no warm days;
  - a hot-only deployment with 6 nodes shows the dedicated masters and sends
    nodes "6";
  - the warm size ladder's 8 GiB rung sends 8Gi memory and 1024Gi disk (1:128).

Availability zones (ADR-077 amendment 2), with `cluster_capacity` answered
with a server count of the check's choosing:

  - 1 server: no zone choice, and no `zones` in the body;
  - 3 servers: 3 zones by default, one hot node per zone (still 3 in all),
    `zones` 3 and `nodes` "1"; an added cold sends 1 node per zone; back to
    1 zone, the counts nobody typed become 3 hot and 2 cold again;
  - 2 servers: no 3-zone choice, and 2 zones warn about the quorum.

Usage: tier_cards_check.py <base_url> <user> <pw>
       VELOX_SESSION_COOKIE=<value> tier_cards_check.py <base_url>
The second form reuses an existing console session instead of typing a
password (a local test loop that must not handle the real one).
"""
import json
import os
import re
import sys

from playwright.sync_api import sync_playwright

base = sys.argv[1].rstrip("/")
user = sys.argv[2] if len(sys.argv) > 2 else None
pw = sys.argv[3] if len(sys.argv) > 3 else None
cookie = os.environ.get("VELOX_SESSION_COOKIE")
if not cookie and not (user and pw):
    sys.exit(__doc__)

bodies = []
failures = []
# The server count `cluster_capacity` answers with; every check sets its own
# (the dev cluster has one server, so 1 keeps the tier checks on today's path).
servers = {"n": 1}
# What every server has free (`cluster_capacity.rooms`, ADR-077 amendment 3);
# a check that needs other rooms sets its own and puts these back.
GI = 1 << 30
ROOMS = [{"name": f"s{i}", "cpu_millis": 8000, "mem_bytes": 64 * GI} for i in range(3)]
rooms = {"v": ROOMS}


def fail(name, msg):
    failures.append(f"{name}: {msg}")
    print(f"FAIL {name}: {msg}")


def ok(name):
    print(f"ok   {name}")


def tid(page, t):
    return page.locator(f'[data-testid="{t}"]')


def open_wizard(page, name="tcheck"):
    page.goto(f"{base}/deployments/new", wait_until="domcontentloaded")
    page.wait_for_selector('input[name="name"]', timeout=30000)
    page.fill('input[name="name"]', name)


def next_step(page):
    tid(page, "wizard-next").click()
    page.wait_for_timeout(250)


def submit(page):
    """Walk to the review step and create; return the intercepted body."""
    while tid(page, "create-submit").count() == 0:
        next_step(page)
    n = len(bodies)
    tid(page, "create-submit").click()
    for _ in range(50):
        if len(bodies) > n:
            return bodies[-1]
        page.wait_for_timeout(100)
    raise AssertionError("no create_cluster request was sent")


def default_path(page, purpose):
    open_wizard(page)
    tid(page, f"purpose-{purpose}").click()
    body = submit(page)
    name = f"default_path[{purpose}]"
    if body.get("nodes") != "" or body.get("tiers") is not None or body.get("size") != "small":
        return fail(name, f"body changed: nodes={body.get('nodes')!r} tiers={body.get('tiers')!r} size={body.get('size')!r}")
    ok(name)


def search_has_no_tiers(page):
    open_wizard(page)
    tid(page, "purpose-search").click()
    next_step(page)
    if tid(page, "tier-card-hot").count() != 1:
        return fail("search_has_no_tiers", "no hot card")
    if tid(page, "tier-add-warm").count() or tid(page, "tier-add-cold").count():
        return fail("search_has_no_tiers", "search offers warm/cold")
    ok("search_has_no_tiers")


def adding_warm(page):
    open_wizard(page)
    next_step(page)
    if not tid(page, "tier-card-hot").is_visible():
        return fail("adding_warm", "tier-card-hot not visible")
    if tid(page, "tier-days-hot").count():
        return fail("adding_warm", "hot days shown before any tier is added")
    tid(page, "tier-add-warm").click()
    if not (tid(page, "tier-days-warm").is_visible() and tid(page, "tier-days-hot").is_visible()):
        return fail("adding_warm", "days not shown after adding warm")
    tid(page, "wizard-back").click()
    ret = tid(page, "create-retention")
    if not ret.is_disabled() or ret.input_value() != "10":
        return fail("adding_warm", f"retention not the lifecycle total: {ret.input_value()!r}, disabled={ret.is_disabled()}")
    ok("adding_warm")


def cold_without_warm(page):
    open_wizard(page)
    next_step(page)
    tid(page, "tier-add-warm").click()
    tid(page, "tier-days-warm").fill("9")
    tid(page, "tier-add-cold").click()
    tid(page, "tier-remove-warm").click()
    body = submit(page)
    tiers = body.get("tiers") or {}
    if tiers.get("warm") is not None:
        return fail("cold_without_warm", f"warm still sent: {tiers.get('warm')}")
    if tiers.get("days") != {"hot": 3, "cold": 14}:
        return fail("cold_without_warm", f"days {tiers.get('days')}")
    if (tiers.get("cold") or {}).get("nodes") != 2:
        return fail("cold_without_warm", f"cold {tiers.get('cold')}")
    if body.get("retention_days") is not None:
        return fail("cold_without_warm", f"retention_days sent with tiers: {body.get('retention_days')}")
    ok("cold_without_warm")


def hot_only_masters(page):
    open_wizard(page)
    next_step(page)
    tid(page, "tier-hot-per-zone").fill("6")
    if not tid(page, "tier-masters").is_visible():
        return fail("hot_only_masters", "no masters line at 6 hot nodes")
    body = submit(page)
    if body.get("nodes") != "6" or body.get("tiers") is not None:
        return fail("hot_only_masters", f"nodes={body.get('nodes')!r} tiers={body.get('tiers')!r}")
    ok("hot_only_masters")


def warm_ladder(page):
    open_wizard(page)
    next_step(page)
    tid(page, "tier-add-warm").click()
    tid(page, "tier-warm-size").select_option("8Gi")
    body = submit(page)
    warm = (body.get("tiers") or {}).get("warm") or {}
    if warm.get("memory") != "8Gi" or warm.get("disk") != "1024Gi":
        return fail("warm_ladder", f"warm {warm}")
    ok("warm_ladder")


def hot_cpu_survives_preset(page):
    """The CPU field is always open now (ADR-077 amendment 3): a CPU typed is
    seen, so it is checked and it stays across a preset change."""
    open_wizard(page)
    next_step(page)
    tid(page, "tier-add-warm").click()
    tid(page, "tier-hot-size").select_option("custom")
    tid(page, "tier-hot-cpu").fill("100m")
    if not tid(page, "wizard-next").is_disabled():
        return fail("hot_cpu_survives_preset", "a CPU below the floor does not block Next")
    tid(page, "tier-hot-cpu").fill("1")
    tid(page, "tier-hot-size").select_option("small")
    body = submit(page)
    hot = (body.get("tiers") or {}).get("hot") or {}
    if hot.get("cpu") is not None or (body.get("cpu") or {}).get("nodes") != "1":
        return fail("hot_cpu_survives_preset", f"tiers.hot.cpu={hot.get('cpu')!r} cpu={body.get('cpu')!r}")
    ok("hot_cpu_survives_preset")


def cpu_hot_preset_open(page):
    open_wizard(page)
    next_step(page)
    field = tid(page, "tier-hot-cpu")
    if not field.is_visible():
        return fail("cpu_hot_preset_open", "no CPU field on the small preset")
    if field.get_attribute("placeholder") != "500m":
        return fail("cpu_hot_preset_open", f"placeholder {field.get_attribute('placeholder')!r}")
    body = submit(page)
    if body.get("cpu") is not None:
        return fail("cpu_hot_preset_open", f"an untouched create sent cpu={body.get('cpu')!r}")
    ok("cpu_hot_preset_open")


def cpu_payload_map(page):
    open_wizard(page)
    next_step(page)
    tid(page, "tier-hot-cpu").fill("2")
    tid(page, "tier-add-warm").click()
    tid(page, "tier-warm-cpu").fill("1")
    tid(page, "cpu-dashboards").fill("300m")
    body = submit(page)
    hot = (body.get("tiers") or {}).get("hot") or {}
    if body.get("cpu") != {"nodes": "2", "warm": "1", "dashboards": "300m"} or "cpu" in hot:
        return fail("cpu_payload_map", f"cpu={body.get('cpu')!r} tiers.hot={hot!r}")
    ok("cpu_payload_map")


def cpu_comma_decimal(page):
    open_wizard(page)
    next_step(page)
    tid(page, "tier-hot-cpu").fill("1,5")
    if tid(page, "wizard-next").is_disabled():
        return fail("cpu_comma_decimal", "1,5 blocks Next")
    body = submit(page)
    if (body.get("cpu") or {}).get("nodes") != "1.5":
        return fail("cpu_comma_decimal", f"cpu={body.get('cpu')!r}")
    ok("cpu_comma_decimal")


def cpu_floor(page):
    open_wizard(page)
    next_step(page)
    tid(page, "tier-hot-cpu").fill("400m")
    if not tid(page, "wizard-next").is_disabled():
        return fail("cpu_floor", "400m does not block Next")
    ok("cpu_floor")


def fit_room_shown(page):
    open_wizard(page)
    next_step(page)
    try:
        tid(page, "fit-room").first.wait_for(timeout=15000)
    except Exception:
        return fail("fit_room_shown", "no free-room line")
    text = tid(page, "fit-room").inner_text()
    if "8" not in text or "10%" not in text:
        return fail("fit_room_shown", f"room line {text!r}")
    ok("fit_room_shown")


def fit_blocks_on_cpu(page):
    """The CPU in effect must fit what the servers have free (ADR-077
    amendment 3): hot Custom at 48Gi suggests 12 vCPU, above any 8 vCPU room —
    untiered (sent) and tiered (derived by the server) alike; 4 vCPU fits."""
    for tiered in (False, True):
        open_wizard(page)
        next_step(page)
        if tiered:
            tid(page, "tier-add-warm").click()
        tid(page, "tier-hot-size").select_option("custom")
        page.fill("#create-mem", "48Gi")
        page.fill("#create-disk", "100Gi")
        try:
            tid(page, "fit-err").first.wait_for(timeout=15000)
        except Exception:
            return fail("fit_blocks_on_cpu", f"tiered={tiered}: no fit error for a suggested 12 vCPU")
        if not tid(page, "wizard-next").is_disabled():
            return fail("fit_blocks_on_cpu", f"tiered={tiered}: 12 vCPU does not block Next")
        tid(page, "tier-hot-cpu").fill("4")
        page.wait_for_timeout(200)
        if tid(page, "fit-err").count():
            return fail("fit_blocks_on_cpu", f"tiered={tiered}: 4 vCPU still refused: {tid(page, 'fit-err').first.inner_text()!r}")
    ok("fit_blocks_on_cpu")


def fit_blocks_on_memory(page):
    rooms["v"] = [{"name": f"s{i}", "cpu_millis": 32000, "mem_bytes": 4 * GI} for i in range(3)]
    try:
        open_wizard(page)
        next_step(page)
        tid(page, "tier-hot-size").select_option("custom")
        page.fill("#create-mem", "6Gi")
        page.fill("#create-disk", "100Gi")
        try:
            tid(page, "fit-err").first.wait_for(timeout=15000)
        except Exception:
            return fail("fit_blocks_on_memory", "no fit error for 6Gi pods on 4Gi rooms")
        if not tid(page, "wizard-next").is_disabled():
            return fail("fit_blocks_on_memory", "6Gi on 4Gi rooms does not block Next")
        ok("fit_blocks_on_memory")
    finally:
        rooms["v"] = ROOMS


def dedicated_closed_by_default(page):
    """ADR-077 amendment 4: no dedicated pool and no Dashboards size unless
    asked for — the default path sends today's body."""
    open_wizard(page)
    next_step(page)
    for kind in ("ml", "coord"):
        if tid(page, f"dedicated-add-{kind}").count() != 1:
            return fail("dedicated_closed_by_default", f"no add button for {kind}")
    body = submit(page)
    if body.get("dedicated") or body.get("dashboards"):
        return fail("dedicated_closed_by_default", f"dedicated={body.get('dedicated')!r} dashboards={body.get('dashboards')!r}")
    ok("dedicated_closed_by_default")


def ml_payload(page):
    open_wizard(page)
    next_step(page)
    tid(page, "dedicated-add-ml").click()
    if tid(page, "dedicated-ml-cpu").get_attribute("placeholder") != "2":
        return fail("ml_payload", f"suggested CPU {tid(page, 'dedicated-ml-cpu').get_attribute('placeholder')!r}, not 2")
    tid(page, "dedicated-ml-cpu").fill("3")
    body = submit(page)
    if body.get("dedicated") != {"ml": {"nodes": 1, "memory": "4Gi", "disk": "20Gi"}}:
        return fail("ml_payload", f"dedicated={body.get('dedicated')!r}")
    if (body.get("cpu") or {}).get("ml") != "3":
        return fail("ml_payload", f"cpu={body.get('cpu')!r}")
    ok("ml_payload")


def coord_counts_for_masters(page):
    open_wizard(page)
    next_step(page)
    tid(page, "dedicated-add-coord").click()
    tid(page, "dedicated-coord-nodes").fill("3")
    page.wait_for_timeout(200)
    if not tid(page, "tier-masters").is_visible():
        return fail("coord_counts_for_masters", "3 hot + 3 coordinating shows no masters")
    tid(page, "dedicated-coord-nodes").fill("2")
    page.wait_for_timeout(200)
    if tid(page, "tier-masters").count() and tid(page, "tier-masters").is_visible():
        return fail("coord_counts_for_masters", "3 hot + 2 coordinating shows masters")
    ok("coord_counts_for_masters")


def dashboards_sizing_payload(page):
    open_wizard(page)
    next_step(page)
    tid(page, "dashboards-memory").fill("2Gi")
    tid(page, "dashboards-replicas").fill("2")
    body = submit(page)
    if body.get("dashboards") != {"memory": "2Gi", "replicas": 2}:
        return fail("dashboards_sizing_payload", f"dashboards={body.get('dashboards')!r}")
    ok("dashboards_sizing_payload")


def dedicated_field_errors(page):
    """A field the server would refuse is an inline error that blocks the
    step — a blank count never becomes NaN in the body."""
    cases = [
        ("dedicated-ml-nodes", ""), ("dedicated-ml-nodes", "0"), ("dedicated-ml-disk", "1Gi"),
        ("dashboards-memory", "256Mi"), ("dashboards-replicas", "4"),
    ]
    for field, value in cases:
        open_wizard(page)
        next_step(page)
        if field.startswith("dedicated-ml"):
            tid(page, "dedicated-add-ml").click()
        tid(page, field).fill(value)
        page.wait_for_timeout(200)
        if not tid(page, "wizard-next").is_disabled():
            return fail("dedicated_field_errors", f"{field}={value!r} does not block Next")
        if field.startswith("dedicated-ml") and not tid(page, "dedicated-card-ml").locator(".hint").filter(has_text=" ").count():
            return fail("dedicated_field_errors", f"{field}={value!r}: no error under the card")
    ok("dedicated_field_errors")


def dedicated_fit_blocks(page):
    open_wizard(page)
    next_step(page)
    tid(page, "dedicated-add-ml").click()
    tid(page, "dedicated-ml-nodes").fill("4")
    tid(page, "dedicated-ml-cpu").fill("7")
    try:
        tid(page, "dedicated-card-ml").locator('[data-testid="fit-err"]').wait_for(timeout=15000)
    except Exception:
        return fail("dedicated_fit_blocks", "no fit error on the ML card for 4 x 7 vCPU on 3 x 8 vCPU")
    if not tid(page, "wizard-next").is_disabled():
        return fail("dedicated_fit_blocks", "the ML fit error does not block Next")
    ok("dedicated_fit_blocks")


def cap_bars_count_dedicated(page):
    """The memory/disk bars count what the create reserves: the dedicated
    pools, Dashboards' memory x replicas, and masters a dedicated pool
    brings in (ADR-077 amendment 4)."""
    gi = 1 << 30
    open_wizard(page)
    next_step(page)
    if tid(page, "wiz-cap-mem").count() == 0:
        return fail("cap_bars_count_dedicated", "no memory bar (wiz-cap-mem)")
    mem = lambda: int(tid(page, "wiz-cap-mem").get_attribute("data-add"))
    disk = lambda: int(tid(page, "wiz-cap-disk").get_attribute("data-add")) if tid(page, "wiz-cap-disk").count() else None
    m0, d0 = mem(), disk()
    tid(page, "dedicated-add-ml").click()
    page.wait_for_timeout(200)
    if mem() - m0 != 4 * gi:
        return fail("cap_bars_count_dedicated", f"ML adds {(mem() - m0) / gi} GiB of memory, not 4")
    if d0 is not None and disk() - d0 != 20 * gi:
        return fail("cap_bars_count_dedicated", f"ML adds {(disk() - d0) / gi} GiB of disk, not 20")
    tid(page, "dashboards-replicas").fill("2")
    page.wait_for_timeout(200)
    if mem() - m0 != 5 * gi:
        return fail("cap_bars_count_dedicated", f"a 2nd 1Gi Dashboards: {(mem() - m0) / gi} GiB, not 5")
    # a fresh form: 3 hot + 2 coordinating = 5 (no masters), + 1 = 6 > 5
    open_wizard(page)
    next_step(page)
    tid(page, "dedicated-add-coord").click()
    tid(page, "dedicated-coord-nodes").fill("2")
    page.wait_for_timeout(200)
    two = mem()
    tid(page, "dedicated-coord-nodes").fill("3")
    page.wait_for_timeout(200)
    # one more 4Gi coordinating node AND the masters it brings in
    if mem() - two <= 4 * gi:
        return fail("cap_bars_count_dedicated", "masters a dedicated pool brings in are not counted")
    ok("cap_bars_count_dedicated")


def cpu_masters_dropped(page):
    open_wizard(page)
    next_step(page)
    tid(page, "tier-add-warm").click()
    tid(page, "tier-warm-per-zone").fill("3")
    if not tid(page, "cpu-masters").is_visible():
        return fail("cpu_masters_dropped", "no masters CPU at 6 nodes")
    tid(page, "cpu-masters").fill("1")
    tid(page, "tier-remove-warm").click()
    if tid(page, "tier-masters").count():
        return fail("cpu_masters_dropped", "masters still shown at 3 nodes")
    body = submit(page)
    if "masters" in (body.get("cpu") or {}):
        return fail("cpu_masters_dropped", f"cpu={body.get('cpu')!r}")
    ok("cpu_masters_dropped")


def tiered_preset_cpu_total(page):
    """Tiered, the server derives hot's CPU from memory (3Gi -> 750m request,
    1500m limit): the medium card must total 4.5 vCPU for 3 nodes, not the
    untiered preset's 6 (review finding)."""
    open_wizard(page)
    next_step(page)
    tid(page, "tier-hot-size").select_option("medium")
    tid(page, "tier-add-cold").click()
    text = tid(page, "tier-hot-total").inner_text()
    if not re.search(r"4[.,]5 vCPU", text):
        return fail("tiered_preset_cpu_total", f"hot total {text!r}")
    ok("tiered_preset_cpu_total")


def zones_one_server(page):
    servers["n"] = 1
    open_wizard(page)
    next_step(page)
    if page.locator('[data-testid^="zones-"]').count():
        return fail("zones_one_server", "a zone choice on a one-server cluster")
    body = submit(page)
    if body.get("zones") is not None or body.get("nodes") != "":
        return fail("zones_one_server", f"zones={body.get('zones')!r} nodes={body.get('nodes')!r}")
    ok("zones_one_server")


def zones_three_servers(page):
    servers["n"] = 3
    open_wizard(page)
    next_step(page)
    if not tid(page, "zones-3").is_checked():
        return fail("zones_three_servers", "3 zones is not the default")
    if tid(page, "tier-hot-per-zone").input_value() != "1":
        return fail("zones_three_servers", f"hot per zone {tid(page, 'tier-hot-per-zone').input_value()!r}")
    if not re.search(r"\b3 n", tid(page, "tier-hot-total").inner_text()):
        return fail("zones_three_servers", f"hot total {tid(page, 'tier-hot-total').inner_text()!r}")
    body = submit(page)
    if body.get("zones") != 3 or body.get("nodes") != "1":
        return fail("zones_three_servers", f"zones={body.get('zones')!r} nodes={body.get('nodes')!r}")
    ok("zones_three_servers")


def fit_spreads_zones(page):
    """Zones spread a pool one per server (a hard hostname spread): with a
    1.5 vCPU server among two of 4, 3 hot pods of 2 vCPU over 3 zones cannot
    start, though two big servers could pack them (final review)."""
    servers["n"] = 3
    rooms["v"] = [{"name": "a", "cpu_millis": 1500, "mem_bytes": 64 * GI},
                  {"name": "b", "cpu_millis": 4000, "mem_bytes": 64 * GI},
                  {"name": "c", "cpu_millis": 4000, "mem_bytes": 64 * GI}]
    try:
        open_wizard(page)
        next_step(page)
        tid(page, "zones-3").wait_for()
        tid(page, "tier-hot-cpu").fill("2")
        try:
            tid(page, "fit-err").first.wait_for(timeout=15000)
        except Exception:
            return fail("fit_spreads_zones", "3 × 2 vCPU over 3 zones passes with a 1.5 vCPU server")
        if not tid(page, "wizard-next").is_disabled():
            return fail("fit_spreads_zones", "does not block Next")
        tid(page, "tier-hot-cpu").fill("1")
        page.wait_for_timeout(200)
        if tid(page, "fit-err").count():
            return fail("fit_spreads_zones", f"1 vCPU per zone refused: {tid(page, 'fit-err').first.inner_text()!r}")
        ok("fit_spreads_zones")
    finally:
        rooms["v"] = ROOMS


def zones_tier_per_zone(page):
    servers["n"] = 3
    open_wizard(page)
    next_step(page)
    # The capacity (and so the zones) arrives after the wizard renders.
    tid(page, "zones-3").wait_for()
    tid(page, "tier-add-cold").click()
    if tid(page, "tier-cold-per-zone").input_value() != "1":
        return fail("zones_tier_per_zone", f"cold per zone {tid(page, 'tier-cold-per-zone').input_value()!r}")
    body = submit(page)
    tiers = body.get("tiers") or {}
    if body.get("zones") != 3 or (tiers.get("cold") or {}).get("nodes") != 1 or (tiers.get("hot") or {}).get("nodes") != 1:
        return fail("zones_tier_per_zone", f"zones={body.get('zones')!r} tiers={tiers}")
    ok("zones_tier_per_zone")


def zones_back_to_one(page):
    servers["n"] = 3
    open_wizard(page)
    next_step(page)
    tid(page, "zones-3").wait_for()
    tid(page, "tier-add-cold").click()
    tid(page, "zones-1").check()
    hot = tid(page, "tier-hot-per-zone").input_value()
    cold = tid(page, "tier-cold-per-zone").input_value()
    if (hot, cold) != ("3", "2"):
        return fail("zones_back_to_one", f"hot {hot!r} cold {cold!r}")
    body = submit(page)
    if body.get("zones") != 1:
        return fail("zones_back_to_one", f"zones={body.get('zones')!r}")
    ok("zones_back_to_one")


def zones_two_servers(page):
    servers["n"] = 2
    open_wizard(page)
    next_step(page)
    if tid(page, "zones-3").count():
        return fail("zones_two_servers", "3 zones offered on 2 servers")
    if not tid(page, "zones-1").is_checked() or tid(page, "zones-quorum").count():
        return fail("zones_two_servers", "2 servers must default to 1 zone, without the warning")
    tid(page, "zones-2").check()
    if not tid(page, "zones-quorum").is_visible():
        return fail("zones_two_servers", "no quorum warning at 2 zones on 2 servers")
    ok("zones_two_servers")


def zones_error_per_zone(page):
    """Over zones the node error names the per-zone count, not the total:
    "at least 3" next to a "nodes per zone" field led to 3 per zone (review
    finding)."""
    servers["n"] = 2
    open_wizard(page)
    next_step(page)
    tid(page, "zones-2").check()
    tid(page, "tier-hot-per-zone").fill("1")
    text = tid(page, "tier-card-hot").inner_text()
    if not re.search(r"2 (por zona|per zone|por zona)", text):
        return fail("zones_error_per_zone", f"hot card {text!r}")
    ok("zones_error_per_zone")


with sync_playwright() as p:
    b = p.chromium.launch()
    ctx = b.new_context(ignore_https_errors=True)
    # The alert tray floats over the wizard's buttons on a busy dev cluster.
    ctx.add_init_script(
        "document.addEventListener('DOMContentLoaded',()=>{const s=document.createElement('style');"
        "s.textContent='[data-testid=alert-tray]{display:none!important}';document.head.appendChild(s);});")
    if cookie:
        ctx.add_cookies([{"name": "velox_session", "value": cookie, "url": base}])
    page = ctx.new_page()

    def intercept(route):
        bodies.append(json.loads(route.request.post_data or "{}"))
        route.fulfill(status=200, content_type="application/json", body='"tcheck-fake"')

    page.route("**/api/create_cluster", intercept)

    def capacity(route):
        resp = route.fetch()
        try:
            data = resp.json()
        except Exception:
            data = {}
        data["servers"] = servers["n"]
        data["rooms"] = rooms["v"]
        route.fulfill(status=200, content_type="application/json", body=json.dumps(data))

    page.route("**/api/cluster_capacity", capacity)
    # The fake deployment does not exist: keep the SPA on the wizard.
    page.route("**/deployments/tcheck-fake/**", lambda r: r.abort())

    if not cookie:
        page.goto(base, wait_until="domcontentloaded")
        page.wait_for_selector('input[name="username"]', timeout=20000)
        page.fill('input[name="username"]', user)
        page.fill('input[name="password"]', pw)
        page.click('button[type="submit"]')
    page.goto(base, wait_until="domcontentloaded")
    page.wait_for_selector('[data-testid="nav-deployments"]', timeout=60000)

    for check in (
        lambda: default_path(page, "observability"),
        lambda: default_path(page, "search"),
        lambda: search_has_no_tiers(page),
        lambda: adding_warm(page),
        lambda: cold_without_warm(page),
        lambda: hot_only_masters(page),
        lambda: warm_ladder(page),
        lambda: hot_cpu_survives_preset(page),
        lambda: cpu_hot_preset_open(page),
        lambda: cpu_payload_map(page),
        lambda: cpu_comma_decimal(page),
        lambda: cpu_floor(page),
        lambda: fit_room_shown(page),
        lambda: fit_blocks_on_cpu(page),
        lambda: fit_blocks_on_memory(page),
        lambda: cpu_masters_dropped(page),
        lambda: tiered_preset_cpu_total(page),
        lambda: zones_one_server(page),
        lambda: zones_three_servers(page),
        lambda: fit_spreads_zones(page),
        lambda: zones_tier_per_zone(page),
        lambda: zones_back_to_one(page),
        lambda: zones_two_servers(page),
        lambda: zones_error_per_zone(page),
        lambda: dedicated_closed_by_default(page),
        lambda: ml_payload(page),
        lambda: coord_counts_for_masters(page),
        lambda: dashboards_sizing_payload(page),
        lambda: dedicated_field_errors(page),
        lambda: dedicated_fit_blocks(page),
        lambda: cap_bars_count_dedicated(page),
    ):
        try:
            check()
        except Exception as e:  # a missing hook is a failure, not a crash
            fail("check", str(e).splitlines()[0])
    b.close()

if failures:
    print(f"{len(failures)} failure(s)")
    sys.exit(1)
print("PASS")
