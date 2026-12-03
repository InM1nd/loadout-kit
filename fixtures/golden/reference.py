#!/usr/bin/env python3
"""Independent oracle for the golden fixture.

Re-derives every figure in expected.json from transcript.jsonl, its subagent
transcripts and rates.json, without sharing code with the Rust crates. Pricing
follows Tandem's usagePricing.ts; detectors follow the cost-forensics spec.

    python3 -I fixtures/golden/reference.py > fixtures/golden/expected.json
"""
import glob
import json
import os
import re
from datetime import datetime

HERE = os.path.dirname(os.path.abspath(__file__))
K_BOUNDS = (8000, 25000)


def ms(ts):
    return int(datetime.fromisoformat(ts.replace("Z", "+00:00")).timestamp() * 1000)


# ---- pricing (Tandem rules) -------------------------------------------------
def token_rates(e, sfx, std=None, out_fb=None):
    inp = e.get("input_cost_per_token" + sfx)
    out = e.get("output_cost_per_token" + sfx, out_fb)
    if not isinstance(inp, (int, float)) or not isinstance(out, (int, float)):
        return None

    def cache(name, field, fb):
        v = e.get(name + sfx)
        if isinstance(v, (int, float)):
            return v
        if std and std["in"] > 0:
            return std[field] / std["in"] * inp
        return fb

    w5 = cache("cache_creation_input_token_cost", "w5", inp)
    return {"in": inp, "out": out, "read": cache("cache_read_input_token_cost", "read", inp),
            "w5": w5, "w1": cache("cache_creation_input_token_cost_above_1hr", "w1", w5)}


def model_rate(e):
    std = token_rates(e, "")
    if std is None:
        return None
    mult = (e.get("provider_specific_entry") or {}).get("fast")
    tiers = []
    for k in e:
        m = re.fullmatch(r"input_cost_per_token_above_(\d{1,7})k_tokens(_priority|_ultrafast)?", k)
        if m and all(t[0] != int(m.group(1)) * 1000 for t in tiers):
            sfx = f"_above_{m.group(1)}k_tokens"
            tiers.append((int(m.group(1)) * 1000, token_rates(e, sfx, std, std["out"]) or std))
    tiers.sort(key=lambda t: -t[0])
    return {"std": std, "mult": mult, "tiers": tiers}


def load_rates():
    doc = json.load(open(os.path.join(HERE, "rates.json")))
    table = {k.lower(): r for k, v in doc.items() if isinstance(v, dict) and (r := model_rate(v))}
    return table


def lookup(table, model):
    if model in table:
        return table[model]
    if "anthropic/" + model in table:  # vendor beats reseller
        return table["anthropic/" + model]
    hits = [v for k, v in table.items() if k.endswith("/" + model)]
    return hits[0] if len(hits) == 1 else None


def scale(r, m):
    return {k: v * m for k, v in r.items()}


def rates_at(rate, fast, prompt):
    tier = next((r for t, r in rate["tiers"] if prompt > t), None)
    base = tier or rate["std"]
    if fast and rate["mult"]:
        base = scale(base, rate["mult"])
    return base, next((t for t, _ in rate["tiers"] if prompt > t), None)


def cost(r, u):
    one_h = min(u["c1"], u["cc"])
    return {"in": u["in"] * r["in"], "read": u["read"] * r["read"],
            "write": (u["cc"] - one_h) * r["w5"] + one_h * r["w1"], "out": u["out"] * r["out"]}


def total(c):
    return c["in"] + c["read"] + c["write"] + c["out"]


def prefix(u):
    return u["in"] + u["read"] + u["cc"]


# ---- transcript ---------------------------------------------------------------
def counts(u):
    cc = u.get("cache_creation_input_tokens", 0)
    split = u.get("cache_creation")
    c1 = split.get("ephemeral_1h_input_tokens", 0) if isinstance(split, dict) else 0
    return {"in": u.get("input_tokens", 0), "read": u.get("cache_read_input_tokens", 0),
            "cc": cc, "c1": c1, "out": u.get("output_tokens", 0)}


def executor(u):
    """Top-level counts plus one entry per executor ("message") iteration.

    The API keeps only the first iteration's TTL split at the top level, so
    the 1h count is rebuilt from the iterations when their writes agree.
    """
    top = counts(u)
    its = [counts(it) for it in u.get("iterations", []) if it.get("type") == "message"]
    if its and sum(i["cc"] for i in its) == top["cc"] and sum(i["c1"] for i in its) >= top["c1"]:
        top["c1"] = sum(i["c1"] for i in its)
    return top, its


def calls(t):
    return t["its"] or [t["u"]]


def context(t):
    return max(prefix(c) for c in calls(t))


def load_turns():
    files = [(None, os.path.join(HERE, "transcript.jsonl"))]
    for p in sorted(glob.glob(os.path.join(HERE, "transcript", "subagents", "*.jsonl"))):
        files.append((os.path.basename(p)[len("agent-"):-len(".jsonl")], p))
    turns = {}
    for agent, path in files:
        for line in open(path):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            if e.get("type") != "assistant":
                continue
            m = e["message"]
            if m.get("model") in (None, "", "<synthetic>"):
                continue
            key = f'{m.get("id", "")}:{e.get("requestId", "")}'
            u = m["usage"]
            adv = [{"model": it.get("model"), **counts(it)} for it in u.get("iterations", [])
                   if it.get("type") == "advisor_message"]
            top, its = executor(u)
            t = {"agent": e.get("agentId", agent), "model": m["model"], "first": ms(e["timestamp"]),
                 "last": ms(e["timestamp"]), "u": top, "its": its, "fast": u.get("speed") == "fast", "adv": adv}
            if key in turns:
                h = turns[key]
                h["first"], h["last"] = min(h["first"], t["first"]), max(h["last"], t["last"])
                h["u"] = {k: max(h["u"][k], t["u"][k]) for k in h["u"]}
                for j, it in enumerate(t["its"]):
                    if j < len(h["its"]):
                        h["its"][j] = {k: max(h["its"][j][k], it[k]) for k in it}
                    else:
                        h["its"].append(it)
            else:
                turns[key] = t
    chains = {}
    for t in sorted(turns.values(), key=lambda t: t["first"]):
        chains.setdefault(t["agent"], []).append(t)
    return [chains[k] for k in sorted(chains, key=lambda a: (a is not None, a or ""))]


def ttl_of(u):
    return 3_600_000 if u["c1"] > 0 else (300_000 if u["cc"] > 0 else None)


def tiny(u):
    return u["out"] <= 32 and u["in"] + u["cc"] <= max(1024, prefix(u) // 50) and u["read"] >= 2048


def main():
    table = load_rates()
    chains = load_turns()
    exec_cost = adv_cost = tax = tier_sur = ping_spent = ping_saved = 0.0
    cliffs, turn_rows, tier_chains, adv_by_model = [], [], [], {}
    for chain in chains:
        p1 = context(chain[0])
        ttl = None
        last_real_end, last_real_ctx = chain[0]["last"], p1
        pings = [False] * len(chain)
        tier = {"p1": p1, "first": None, "tiered": [], "untiered": None}
        priced = []
        for i, t in enumerate(chain):
            u = t["u"]
            rate = lookup(table, t["model"])
            # Each executor call is its own request: tiers apply per call.
            r, thr = rates_at(rate, t["fast"], context(t))
            parts = [cost(rates_at(rate, t["fast"], prefix(x))[0], x) for x in calls(t)]
            c = {k: sum(p[k] for p in parts) for k in parts[0]}
            untiered = scale(rate["std"], rate["mult"]) if t["fast"] and rate["mult"] else rate["std"]
            sur = total(c) - sum(total(cost(untiered, x)) for x in calls(t))
            a_cost = a_sur = 0.0
            for a in t["adv"]:
                arate = lookup(table, a["model"] or t["model"])
                ar, _ = rates_at(arate, t["fast"], prefix(a))
                ac = total(cost(ar, a))
                a_cost += ac
                a_sur += ac - total(cost(arate["std"], a))
                adv_by_model[a["model"]] = adv_by_model.get(a["model"], 0.0) + ac
            exec_cost += total(c)
            adv_cost += a_cost
            priced.append((r, c, a_cost))
            turn_rows.append({"agent": t["agent"], "turn": i, "costUsd": total(c), "advisorCostUsd": a_cost,
                              "tierThresholdTokens": thr})
            if i > 0:
                tax += sum(min(p1, x["read"]) for x in calls(t)) * r["read"]
                prev = chain[i - 1]
                gap = t["first"] - prev["last"]
                pctx = context(prev)
                if ttl is not None:
                    if gap > ttl and pctx >= 2048 and u["cc"] >= 0.5 * pctx:
                        wt = min(u["cc"], pctx)
                        eff = c["write"] / u["cc"]
                        cliffs.append({"chain": chain, "i": i, "prev_ctx": pctx, "wt": wt, "eff": eff,
                                       "ttl": ttl, "wasted": wt * (eff - r["read"]), "p1": p1, "out": r["out"]})
                    elif tiny(u) and ttl >= gap and gap * 2 >= ttl:
                        pings[i] = True
                        ping_spent += total(c) + a_cost
                    elif pings[i - 1] and gap <= ttl and t["first"] - last_real_end > ttl:
                        w = r["w1"] if ttl == 3_600_000 else r["w5"]
                        ping_saved += min(u["read"], last_real_ctx) * (w - r["read"])
            if not pings[i]:
                last_real_end, last_real_ctx = t["last"], context(t)
            if thr is not None:
                tier_sur += sur + a_sur
                if tier["first"] is None:
                    tier["first"], tier["untiered"] = context(t), untiered
                tier["tiered"].append((context(t), thr, sur, a_sur))
            ttl = ttl_of(u) or ttl
        for cl in cliffs:
            if cl["chain"] is chain:
                nxt = [c2["i"] for c2 in cliffs if c2["chain"] is chain and c2["i"] > cl["i"]]
                end = min(nxt) if nxt else len(chain)
                cl["later"] = [(x["read"], priced[j][0]["read"]) for j in range(cl["i"] + 1, end)
                               for x in calls(chain[j])]
                cl["adv"] = [(priced[j][2], context(chain[j])) for j in range(cl["i"], end) if priced[j][2] > 0]
        if tier["tiered"]:
            tier_chains.append(tier)

    def cliff_saving(cl, k, a):
        new = cl["p1"] + k
        d = cl["prev_ctx"] - new
        s = (cl["wt"] - new) * cl["eff"] + sum(min(d, r) * rr for r, rr in cl["later"])
        if a:
            s += sum(c * max(-1.0, min(1.0, d / p)) for c, p in cl["adv"])
        return s - k * cl["out"]

    def tier_saving(tc, k, a):
        r = tc["untiered"]
        new = tc["p1"] + k
        d = tc["first"] - new
        avoided = sum(e + (x if a else 0.0) for p, thr, e, x in tc["tiered"] if p - d <= thr)
        return avoided - k * r["out"] - new * (r["w5"] - r["read"])

    def bounds(f, items, advisor):
        pts = [sum(f(it, k, a) for it in items) for k in K_BOUNDS for a in ([False, True] if advisor else [False])]
        return min(pts), max(pts)

    tot = exec_cost + adv_cost
    cmin, cmax = bounds(cliff_saving, cliffs, any(cl["adv"] for cl in cliffs))
    tmin, tmax = bounds(tier_saving, tier_chains, any(x for tc in tier_chains for *_, x in tc["tiered"]))
    def r6(x):
        # Keep fixture values off half-microdollar ties so float rounding is unambiguous.
        assert abs((abs(x) * 1e6) % 1 - 0.5) > 1e-4, f"half-microdollar tie: {x}"
        return round(x, 6)

    out = {
        "summary": {"totalTurns": sum(len(c) for c in chains), "totalCostUsd": r6(tot),
                    "executorCostUsd": r6(exec_cost), "advisorCostUsd": r6(adv_cost),
                    "avgTurn1PrefixTokens": context(chains[0][0])},
        "turns": [{**t, "costUsd": r6(t["costUsd"]), "advisorCostUsd": r6(t["advisorCostUsd"])} for t in turn_rows],
        "causes": {
            "cache_cliff": {"costUsd": r6(sum(c["wasted"] for c in cliffs)), "occurrences": len(cliffs)},
            "advisor_share": {"costUsd": r6(adv_cost), "byModel": {k: r6(v) for k, v in adv_by_model.items()}},
            "static_prefix_tax": {"costUsd": r6(tax)},
            "context_tier_jump": {"costUsd": r6(tier_sur),
                                  "occurrences": sum(len(tc["tiered"]) for tc in tier_chains)},
            "cache_keepalive": {"spentUsd": r6(ping_spent), "avoidedRewriteUsd": r6(ping_saved),
                                "netUsd": r6(ping_saved - ping_spent)},
        },
        "recommendations": {
            "fresh_thread_after_cliff": {"savingsUsdMin": r6(cmin), "savingsUsdMax": r6(cmax)},
            "fresh_thread_before_tier": {"savingsUsdMin": r6(tmin), "savingsUsdMax": r6(tmax)},
        },
    }
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
