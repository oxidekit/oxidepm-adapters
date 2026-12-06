"use strict";

const assert = require("node:assert/strict");
const { roadmapModel, presenceModel } = require("../src/assets/source-panels.js");
const release = require("../../ledger/tests/golden/export-json.json");
const presence = require("./fixtures/presence.json");
const now = 1700000000000;

const roadStatus = roadmapModel({ status: "ok", data: [
  { status: "ok", data: release, stale_since: null },
  { status: "unavailable", name: "platform", reason: "bad_shape" },
] });
assert.equal(roadmapModel({ status: "unavailable" }).message, "No roadmap data.");
assert.equal(roadmapModel({ status: "unavailable", reason: "bad_shape" }).message, "Roadmap data is unavailable.");
assert.equal(roadStatus.ledgers[1].message, "Roadmap data is unavailable.");
const roadmap = roadStatus.ledgers[0];
console.log(roadmap.heading);
console.log(roadmap.jump);
for (const stage of roadmap.stages) {
  console.log(stage.name);
  for (const row of stage.rows) {
    console.log([row.title, row.dots, row.state, row.stale ? "Stale" : "",
      row.detail, row.evidence.join(", "), row.live, row.liveStale ? "Live data stale" : ""]
      .filter(Boolean).join(" | "));
  }
}

const host = presence.hosts[0];
host.age_secs = 700;
host.stale = true;
host.agents[0].identity_age_secs = 60;
const report = presenceModel({ status: "ok", data: presence }, now);
assert.equal(presenceModel({ status: "unavailable" }, now).message,
  "No presence data. A presence source is not configured.");
assert.equal(presenceModel({ status: "unavailable", reason: "bad_shape" }, now).message,
  "Presence data is unavailable.");
for (const model of report.hosts) {
  console.log([model.name, model.age + "s", model.stale ? "Stale" : ""].filter(Boolean).join(" | "));
  for (const agent of model.agents) {
    console.log([agent.name, agent.terminal, agent.model, agent.account,
      agent.identityAge === null ? null : agent.identityAge + "s",
      agent.meter === null ? null : agent.meter + "%",
      agent.state,
      agent.outputAge === null ? null : agent.outputAge + "s", agent.stuck ? "Stuck" : null]
      .filter(value => value !== null).join(" | "));
  }
}
