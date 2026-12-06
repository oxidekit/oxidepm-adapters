"use strict";

function roadmapModel(data) {
  const invalid = "Roadmap data is unavailable.";
  if (data.status !== "ok") {
    return { message: data.reason ? invalid : "No roadmap data." };
  }
  return {
    ledgers: data.data.map(entry => {
      if (entry.status !== "ok") return { heading: entry.name, message: invalid };
      const ledger = entry.data;
      const stages = new Map();
      for (const row of ledger.rows) {
        const stage = row.stage;
        if (!stages.has(stage)) stages.set(stage, []);
        stages.get(stage).push({
          title: row.title,
          detail: row.detail_public,
          steps: row.steps,
          dots: "●".repeat(row.steps) + "○".repeat(10 - row.steps),
          state: row.state,
          stale: row.stale !== null,
          evidence: row.evidence.map(item => item.ref ? item.kind + " " + item.ref : item.kind),
          live: row.live?.done != null && row.live.total != null ? row.live.done + "/" + row.live.total : null,
          liveStale: row.live?.stale === true,
        });
      }
      const jump = ledger.road_jump;
      return {
        heading: ledger.name + " · " + ledger.percent + "% · Road version " + ledger.road_version,
        jump: jump ? "redrawn: " + jump.before_percent + "% to " + jump.after_percent + "%: " + jump.reason : null,
        staleSince: entry.stale_since,
        stages: Array.from(stages, ([name, rows]) => ({ name: name || "No stage", rows })),
      };
    }),
  };
}

function presenceModel(data, nowMs) {
  if (data.status !== "ok") {
    return { message: data.reason ? "Presence data is unavailable." :
      "No presence data. A presence source is not configured." };
  }
  const age = at => at != null && Number.isFinite(nowMs) ? Math.floor(Math.max(0, nowMs - at) / 1000) : null;
  return {
    staleSince: data.stale_since,
    hosts: data.data.hosts.map(host => ({
      name: host.host,
      age: host.age_secs,
      stale: host.stale,
      agents: host.agents.map(agent => ({
        name: agent.agent,
        terminal: agent.terminal ?? null,
        model: agent.model ?? null,
        account: agent.account_mask ?? null,
        identityAge: agent.identity_age_secs ?? null,
        meter: agent.meter_pct ?? null,
        state: agent.state,
        outputAge: age(agent.last_output_at),
        stuck: agent.stuck,
      })),
    })),
  };
}

if (typeof module === "object" && module.exports) {
  module.exports = { roadmapModel, presenceModel };
}
