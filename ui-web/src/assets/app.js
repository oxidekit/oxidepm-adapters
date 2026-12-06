"use strict";

const storageKey = "oxidepm.web.key";
const pollInterval = 10_000;
const laneDebounce = 400;
const laneCacheLifetime = 1000;
const maxReconnectDelay = 30_000;
const byId = id => document.getElementById(id);
const dashboard = byId("dashboard");
const keyPanel = byId("key-panel");
const keyInput = byId("access-key");
const keyStatus = byId("key-status");
const sessionTools = byId("session-tools");
const connection = byId("connection");
const tabs = Array.from(dashboard.querySelectorAll("[role=tab]"));
const laneDetail = byId("lane-detail");
const laneDetailTitle = byId("lane-detail-title");
const laneSummary = byId("lane-summary");
const laneLogs = byId("lane-logs");
const logText = byId("lane-log-text");
const logStatus = byId("lane-log-status");
const refreshLogsButton = byId("refresh-lane-logs");
const answerStatus = byId("answer-status");
const dashboardTitle = document.title;

const renderers = new Map([
  ["lanes", renderLanes],
  ["machine", renderMachine],
  ["agents", renderAgents],
  ["items", renderItems],
  ["questions", renderQuestions],
  ["roadmap", renderRoadmap],
  ["presence", renderPresence],
]);
const panels = new Map(Array.from(renderers.keys(), name => [
  name,
  {
    body: byId(name).querySelector(".panel-body"),
    status: byId(name).querySelector(".panel-status"),
  },
]));

let activeTab = tabs[0];
let session = null;

function element(tag, classes, text) {
  const node = document.createElement(tag);
  if (classes) node.className = classes;
  if (text !== undefined) node.textContent = text;
  return node;
}

function button(text, label, classes) {
  const node = element("button", classes, text);
  node.type = "button";
  node.setAttribute("aria-label", label);
  return node;
}

function focusTarget(body, key) {
  return Array.from(body.querySelectorAll("[data-focus-key]"))
    .find(node => node.dataset.focusKey === key && !node.disabled);
}

function badge(text, color = "") {
  return element("span", "badge " + color, text);
}

function notice(text) {
  return element("p", "notice", text);
}

function empty(text) {
  return element("p", "empty", text);
}

function field(label, value) {
  const row = element("div", "field");
  row.append(element("span", "field-label", label), element("span", "", value ?? "—"));
  return row;
}

function details(entries) {
  const list = element("dl", "details");
  for (const [label, value] of entries) {
    list.append(element("dt", "", label), element("dd", "", value ?? "—"));
  }
  return list;
}

function dateAndTime(value) {
  const timestamp = new Date(value);
  return value != null && Number.isFinite(timestamp.getTime()) ? timestamp.toLocaleString() : "—";
}

function duration(seconds) {
  if (!Number.isFinite(seconds) || seconds < 0) return "—";
  if (seconds < 60) return Math.floor(seconds) + "s";
  if (seconds < 3600) return Math.floor(seconds / 60) + "m " + Math.floor(seconds % 60) + "s";
  const hours = Math.floor(seconds / 3600);
  if (hours < 24) return hours + "h " + Math.floor((seconds % 3600) / 60) + "m";
  return Math.floor(hours / 24) + "d " + (hours % 24) + "h";
}

const number = new Intl.NumberFormat(undefined, { maximumFractionDigits: 2 });

function bytes(value) {
  if (!Number.isFinite(value) || value < 0) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return number.format(value) + " " + units[unit];
}

function lanePriority(lane) {
  switch (lane.state) {
    case "failed":
    case "errored":
    case "unhealthy":
      return 0;
    case "running":
      return lane.stuck ? 1 : 3;
    case "building":
    case "starting":
    case "stopping":
      return 3;
    case "done":
    case "stopped":
      return 4;
    default:
      return 2;
  }
}

function verdictColor(verdict) {
  switch (verdict) {
    case "pass": return "good";
    case "fail": return "danger";
    case "hold": return "warn";
    default: return "";
  }
}

function laneResult(lane) {
  const content = element("div", "result");
  if (lane.verdict) content.append(badge(lane.verdict.state, verdictColor(lane.verdict.state)));
  if (lane.last_commit?.subject) {
    content.append(element("div", "result-subject", lane.last_commit.subject));
  }
  if (!content.hasChildNodes()) content.append(element("span", "muted", "—"));
  return content;
}

function tableCell(label, ...content) {
  const node = element("td");
  node.setAttribute("role", "cell");
  node.append(element("span", "cell-label field-label", label), ...content);
  return node;
}

function laneRow(lane, current) {
  const row = element("tr");
  row.setAttribute("role", "row");
  const name = element("th");
  name.scope = "row";
  name.setAttribute("role", "rowheader");
  if (lane.state !== "running") {
    name.append(element("p", "wait-reason", lane.wait_reason));
  }
  const open = button(lane.name, "Open lane " + lane.name, "lane-name");
  open.dataset.focusKey = laneKey(lane);
  open.addEventListener("click", () => openLane(current, laneKey(lane)));
  name.append(open);
  if (lane.stale_since) name.append(badge("Stale file", "warn"));

  const colors = ["danger", "warn", "warn", "good", ""];
  const state = element("div", "lane-state");
  state.append(badge(lane.state, colors[lanePriority(lane)]));
  if (lane.stuck) state.append(document.createTextNode(" "), badge("Stuck", "warn"));

  const output = lane.last_output_secs == null ? "—" : duration(lane.last_output_secs) + " ago";
  const cpu = lane.tree ? number.format(lane.tree.cpu_percent) + "%" : null;
  row.append(
    name,
    tableCell("State", state),
    tableCell("Assignment", field("Agent", lane.agent), field("Project", lane.project)),
    tableCell("Tries", element("span", "number", lane.tries)),
    tableCell("Last output", element("span", "number", output)),
    tableCell("Process tree", field("CPU", cpu), field("RAM", bytes(lane.tree?.memory_bytes))),
    tableCell("Result", laneResult(lane)),
  );
  return row;
}

function renderLanes(body, data, current) {
  const lanes = data.lanes.slice().sort((a, b) =>
    lanePriority(a) - lanePriority(b) || a.name.localeCompare(b.name));
  const count = lanes.filter(lane => lanePriority(lane) === 0 ||
    ["waiting", "queued", "held", "backoff"].includes(lane.state)).length;
  document.title = "(" + count + " waiting or failed) " + dashboardTitle;
  current.laneData = data;
  renderLaneDetail(current);
  if (lanes.length === 0) {
    body.append(empty("No lanes registered."));
    return;
  }

  const table = element("table", "lane-table");
  table.setAttribute("role", "table");
  table.setAttribute("aria-label", "Lanes");
  const head = table.createTHead();
  head.setAttribute("role", "rowgroup");
  const headings = head.insertRow();
  headings.setAttribute("role", "row");
  for (const label of ["Lane", "State", "Assignment", "Tries", "Last output", "Process tree", "Result"]) {
    const column = element("th", "", label);
    column.scope = "col";
    column.setAttribute("role", "columnheader");
    headings.append(column);
  }
  const rows = table.createTBody();
  rows.setAttribute("role", "rowgroup");
  for (const lane of lanes) rows.append(laneRow(lane, current));
  body.append(table);
}

function laneKey(lane) {
  return lane.id == null ? "name:" + lane.name : String(lane.id);
}

function laneSelection() {
  return new URLSearchParams(window.location.hash.slice(1)).get("lane");
}

function laneFragment(key) {
  return key === null ? window.location.pathname + window.location.search
    : "#" + new URLSearchParams({ lane: key });
}

function openLane(current, key) {
  if (current !== session) return;
  if (key !== laneSelection()) history.pushState(null, "", laneFragment(key));
  syncLaneSelection(current, true);
}

function syncLaneSelection(current, moveFocus = false) {
  const key = laneSelection();
  const previous = current.laneView?.key;
  if (previous !== (key ?? undefined)) {
    current.laneView = key === null ? null : { key, logId: undefined, loading: false };
    logText.textContent = "";
    logText.hidden = true;
    logStatus.textContent = "";
    setLogLoading(false);
  }
  panels.get("lanes").body.hidden = key !== null;
  laneDetail.hidden = key === null;
  renderLaneDetail(current);
  if (moveFocus && activeTab === tabs[0]) {
    if (key !== null) {
      laneDetailTitle.focus();
    } else {
      const previousButton = focusTarget(panels.get("lanes").body, previous);
      (previousButton ?? tabs[0]).focus();
    }
  }
}

function dependencyList(label, names) {
  const group = element("div");
  group.append(element("h3", "field-label", label));
  if (!names.length) {
    group.append(element("p", "muted", "None."));
    return group;
  }
  const list = element("ul", "dependency-list");
  for (const name of names) list.append(element("li", "", name));
  group.append(list);
  return group;
}

function renderLaneDetail(current) {
  const view = current.laneView;
  if (!view) return;
  const data = current.laneData;
  const lane = data?.lanes.find(entry => laneKey(entry) === view.key);
  laneDetailTitle.textContent = lane?.name ?? "Lane detail";
  laneSummary.replaceChildren();
  laneLogs.hidden = !lane;
  if (!lane) {
    laneSummary.append(empty(data ? "Lane not found." : "Loading lane…"));
    return;
  }

  if (lane.wait_reason) laneSummary.append(element("p", "wait-reason", lane.wait_reason));

  const result = element("section", "card");
  result.append(element("h3", "", "Result"));
  if (lane.verdict) {
    result.append(badge(lane.verdict.state, verdictColor(lane.verdict.state)));
    if (lane.verdict.link) result.append(field("Verdict link", lane.verdict.link));
  }
  if (lane.last_commit) {
    result.append(details([
      ["Commit", lane.last_commit.hash],
      ["Subject", lane.last_commit.subject],
      ["Committed at", dateAndTime(lane.last_commit.at)],
    ]));
  }
  if (!lane.verdict && !lane.last_commit) result.append(element("p", "muted", "No result recorded."));
  laneSummary.append(result);

  const dependencies = element("section", "card");
  const dependents = new Set(data.edges.filter(edge => edge.to === lane.name).map(edge => edge.from));
  dependencies.append(
    element("h3", "", "Dependencies"),
    dependencyList("Waits on", lane.waits_on),
    dependencyList("Waited on by", Array.from(dependents)),
  );
  const tree = element("section", "card");
  tree.append(element("h3", "", "Process tree"));
  if (lane.tree) {
    tree.append(details([
      ["Processes", number.format(lane.tree.process_count)],
      ["CPU", number.format(lane.tree.cpu_percent) + "%"],
      ["RAM", bytes(lane.tree.memory_bytes)],
    ]));
  } else {
    tree.append(element("p", "muted", "Process tree unavailable."));
  }
  laneSummary.append(field("Brief link", lane.brief_link), dependencies, tree);
  if (lane.stale_since) {
    laneSummary.append(badge("Stale file since " + dateAndTime(lane.stale_since), "warn"));
  }
  if (view.logId !== lane.id) {
    view.logId = lane.id;
    refreshLogsButton.disabled = lane.id == null;
    logText.textContent = "";
    logText.hidden = true;
    if (lane.id == null) logStatus.textContent = "No process logs for this lane.";
    else void loadLaneLogs(current, view);
  }
}

function stripAnsi(line) {
  return line
    .replace(/(?:\x1b\]|\x9d)[^\x07\x1b\x9c]*(?:\x07|\x1b\\|\x9c|$)/g, "")
    .replace(/(?:\x1b[P^_X]|[\x90\x98\x9e\x9f])[^\x1b\x9c]*(?:\x1b\\|\x9c|$)/g, "")
    .replace(/(?:\x1b\[|\x9b)[0-?]*[ -/]*[@-~]|\x1b[ -/]*[0-~]|[\x1b\x80-\x9f]/g, "");
}

function setLogLoading(loading) {
  refreshLogsButton.setAttribute("aria-disabled", String(loading));
}

async function loadLaneLogs(current, view) {
  if (view.logId == null || view.loading) return;
  view.loading = true;
  setLogLoading(true);
  logStatus.textContent = "Loading logs…";
  try {
    const { data } = await apiRequest("/api/processes/" + encodeURIComponent(view.logId) + "/logs?lines=100", current);
    if (session !== current || current.laneView !== view) return;
    const text = data.slice(-100).map(stripAnsi).join("\n");
    logText.textContent = text;
    logText.hidden = !text;
    logStatus.textContent = text ? "" : "No log output.";
  } catch (error) {
    if (session === current && current.laneView === view) logStatus.textContent = error.message;
  } finally {
    view.loading = false;
    if (session === current && current.laneView === view) setLogLoading(false);
  }
}

function sourceNotice(body, envelope, name) {
  if (envelope.stale_since) {
    body.append(notice(name + " data is stale. Last updated " + dateAndTime(envelope.stale_since) + "."));
  }
}

function bar(value, limit, color = "", threshold = null) {
  const track = element("div", "track");
  track.setAttribute("aria-hidden", "true");
  const portion = reading => (limit > 0 ? Math.min(1, reading / limit) * 100 : 0) + "%";
  const fill = element("span", "track-fill " + color);
  fill.style.width = portion(value);
  track.append(fill);
  if (threshold !== null) {
    const tick = element("span", "threshold-tick");
    tick.style.left = portion(threshold);
    track.append(tick);
  }
  return track;
}

function isPercentMetric(name) {
  return name.startsWith("psi_") || /_percent(?:[.]|$)/.test(name);
}

function metricValue(name, value) {
  if (/(?:^|_)bytes(?:[.]|$)/.test(name)) return bytes(value);
  return number.format(value) + (isPercentMetric(name) ? "%" : "");
}

function machineMetric(name, metric) {
  const card = element("article", "card");
  const label = element("div", "metric-label");
  label.append(element("h3", "", name));
  card.append(label);
  if (!Number.isFinite(metric?.value) || metric.value < 0 || metric.availability !== "available") {
    card.append(element("p", "muted", metric?.sampler_stale ? "Sampler is stale." : "Reading unavailable."));
    return card;
  }

  // Guard includes the active floor in the reading's reason, when a floor is configured.
  const floor = typeof metric.reason === "string"
    ? metric.reason.match(/(?:warn|freeze) (?:enter|exit) [<>]=? (\d+(?:\.\d+)?)(?=\)$)/)
    : null;
  const threshold = floor && Number.isFinite(Number(floor[1])) ? Number(floor[1]) : null;
  const color = metric.level === "freeze" ? "danger" : metric.level === "warn" ? "warn" : "";
  const reading = metric.value;
  label.append(element("span", "number", metricValue(name, reading)));
  const limit = isPercentMetric(name)
    ? Math.max(100, reading, threshold ?? 0)
    : Math.max(1, reading, threshold ?? 0) * 1.1;
  card.append(bar(reading, limit, color, threshold));
  if (metric.level) card.append(badge(metric.level, color));
  if (threshold !== null) {
    card.append(field("Threshold", metricValue(name, threshold)));
  }
  return card;
}

function renderMachine(body, envelope) {
  if (envelope.status !== "ok" || !envelope.data) {
    body.append(empty("Machine data is unavailable. Check the feed-guard.sh feeder."));
    return;
  }
  sourceNotice(body, envelope, "Machine");
  const { state, metrics } = envelope.data;
  body.append(notice("Guard is reporting " + state + "."));
  const cards = element("div", "cards");
  for (const [name, metric] of Object.entries(metrics)) cards.append(machineMetric(name, metric));
  body.append(cards.hasChildNodes() ? cards : empty("No metrics reported by Guard."));
}

function agentGroup(title, cards, emptyMessage) {
  const group = element("section", "card");
  group.append(element("h2", "", title));
  group.append(...(cards.length ? cards : [element("p", "muted", emptyMessage)]));
  return group;
}

function renderAgents(body, envelope, current) {
  const { slots, holds, resets } = envelope.data;
  current.holds = [];
  if (envelope.status !== "ok") body.append(notice("Agents source data is unavailable."));
  sourceNotice(body, envelope, "Agents");
  const groups = element("div", "agent-groups");
  groups.append(
    agentGroup("Slots", slots.map(slot => {
      const row = element("div", "card");
      row.append(field(slot.pool, slot.used + " / " + slot.max), bar(slot.used, slot.max));
      return row;
    }), "No slot counts reported."),
    agentGroup("Holds", holds.map(hold => {
      const row = element("div", "card");
      const expiry = element("p", "muted number");
      row.append(field(hold.app, hold.reason), expiry);
      current.holds.push({ node: expiry, until: hold.until });
      return row;
    }), "No active holds reported."),
    agentGroup("Reset times", resets.map(reset => field(reset.agent, dateAndTime(reset.resets_at))),
      "No reset times reported."),
  );
  body.append(groups);
  updateHoldCountdowns(current);
}

function updateHoldCountdowns(current) {
  for (const { node, until } of current.holds) {
    const seconds = Math.ceil((Date.parse(until) - Date.now()) / 1000);
    let text = "No expiry set";
    if (Number.isFinite(seconds)) text = seconds > 0 ? "Expires in " + duration(seconds) : "Expired";
    if (node.textContent !== text) node.textContent = text;
  }
}

function renderItems(body, envelope) {
  if (envelope.status !== "ok") {
    body.append(empty("Items are unavailable. Check the feed-sentinel.sh feeder."));
    return;
  }
  sourceNotice(body, envelope, "Items");
  if (!envelope.data.items.length) body.append(empty("No Sentinel items."));
  for (const item of envelope.data.items) {
    const card = element("article", "card");
    const head = element("div", "card-header");
    head.append(element("h3", "", item.label), badge(item.severity, item.severity === "critical" ? "danger" : "warn"));
    card.append(head, details([
      ["State", item.state],
      ["Kind", item.kind],
      ["Reading", item.reading],
      ["Last seen", dateAndTime(item.last_seen)],
    ]));
    if (item.explanation) card.append(element("p", "explanation", item.explanation));
    body.append(card);
  }
}

function renderQuestions(body, envelope, current) {
  clearTimeout(current.questionTimer);
  if (envelope.status !== "ok") {
    body.append(empty("Question inbox is unavailable."));
    return;
  }
  sourceNotice(body, envelope, "Questions");
  const { questions, skipped } = envelope.data;
  scheduleQuestionDeadline(current, questions);
  const drafts = new Map(Array.from(panels.get("questions").body.querySelectorAll("input"),
    input => [input.dataset.focusKey, input.value]));
  if (skipped) body.append(notice(number.format(skipped) + " unreadable inbox entries."));
  if (!questions.length) body.append(empty("No questions in the inbox."));
  for (const question of questions) {
    const card = element("article", "card");
    const head = element("div", "card-header");
    head.append(
      element("h3", "question-text", question.text),
      badge(question.status, question.status === "open" ? "info" : ""),
    );
    card.append(head, details([
      ["Asked by", question.asked_by],
      ["Asked at", dateAndTime(question.asked_at)],
    ]));
    if (question.kind === "approval") {
      card.append(element("p", "muted", "Use oxidepm approvals in a terminal to decide this request."),
        element("code", "command", question.decide_with));
    } else {
      choiceControls(card, question, current, drafts);
    }
    if (question.answered_by) {
      card.append(details([
        ...(question.answer === undefined ? [] : [["Answer", question.answer]]),
        ["Answered by", question.answered_by],
        ["Answered at", dateAndTime(question.answered_at)],
      ]));
    }
    body.append(card);
  }
}

function answerButton(current, question, label, name, allowed, action) {
  const control = button(label, name, "button quiet");
  control.dataset.focusKey = JSON.stringify([question.id, name]);
  control.dataset.answerAction = "";
  control.disabled = !allowed;
  control.setAttribute("aria-disabled", String(current.answering));
  if (action) control.addEventListener("click", action);
  return control;
}

function choiceControls(card, question, current, drafts) {
  if (question.status === "answered") return;
  const actions = element("div", "question-actions");
  for (const option of question.options) {
    const label = option === question.recommended_default ? option + " (recommended)" : option;
    actions.append(answerButton(current, question, label, "Choose " + label, question.can_answer,
      () => void submitQuestion(current, question, option)));
  }
  actions.append(answerButton(current, question, "Accept default", "Accept default", question.can_accept_default,
    () => void submitQuestion(current, question)));
  card.append(actions);

  if (question.allow_text && question.can_answer) {
    const form = element("form", "question-form");
    const label = element("label", "field-label", "Free-text answer");
    const input = element("input", "answer-input");
    input.required = true;
    input.dataset.focusKey = JSON.stringify([question.id, "Free-text answer"]);
    input.value = drafts.get(input.dataset.focusKey) ?? "";
    label.append(input);
    const submit = answerButton(current, question, "Send answer", "Send answer as free text", true);
    submit.type = "submit";
    form.append(label, submit);
    input.addEventListener("input", () => input.setCustomValidity(""));
    form.addEventListener("submit", event => {
      event.preventDefault();
      if (current.answering) return;
      const value = input.value.trim();
      if (!value || Array.from(value).length > 500) {
        input.setCustomValidity("Enter an answer of 1 to 500 characters.");
        input.reportValidity();
        return;
      }
      void submitQuestion(current, question, value);
    });
    card.append(form);
  }
}

async function submitQuestion(current, question, answer) {
  if (current !== session || current.answering) return;
  current.answering = true;
  setAnswerBusy(true);
  answerStatus.textContent = "Submitting answer…";
  try {
    const { confirm } = await apiRequest("/api/confirm", current, { method: "POST" });
    if (current !== session) return;
    if (typeof confirm !== "string" || !confirm) throw new Error("Confirmation was unavailable.");
    const base = "/api/questions/" + encodeURIComponent(question.id);
    const headers = { "X-OXD-Confirm": confirm };
    let body;
    if (answer !== undefined) {
      headers["Content-Type"] = "application/json";
      body = JSON.stringify({ answer });
    }
    await apiRequest(base + (body ? "/answer" : "/accept-default"), current, {
      method: "POST", headers, body,
    });
    if (current === session) answerStatus.textContent = "Answer recorded.";
  } catch (error) {
    if (current === session) answerStatus.textContent = error.message;
  } finally {
    if (current === session) {
      current.answering = false;
      setAnswerBusy(false);
      void refresh("questions");
    }
  }
}

function setAnswerBusy(busy) {
  for (const control of panels.get("questions").body.querySelectorAll("[data-answer-action]")) {
    control.setAttribute("aria-disabled", String(busy));
  }
}

function scheduleQuestionDeadline(current, questions) {
  clearTimeout(current.questionTimer);
  if (activeTab.id !== "tab-questions") return;
  const now = Date.now();
  const future = questions.filter(question =>
    question.kind === "choice" && question.status === "open" && question.timeout_secs != null)
    .map(question => Date.parse(question.asked_at) + question.timeout_secs * 1000)
    .filter(at => at > now);
  if (future.length) {
    const delay = Math.min(Math.min(...future) - now, 2_147_483_647);
    current.questionTimer = setTimeout(() => void refresh("questions"), delay);
  }
}

async function loadRoadmaps(current) {
  const index = await apiRequest("/api/roadmap", current);
  if (index.status !== "ok") return index;
  const data = await Promise.all(index.data.map(async entry => {
    if (entry.status === "unavailable") return entry;
    let report;
    try {
      report = await apiRequest("/api/roadmap/" + encodeURIComponent(entry.name), current);
    } catch {
      report = { status: "unavailable" };
    }
    return { ...report, name: entry.name };
  }));
  return { status: "ok", data };
}

function renderRoadmap(body, envelope) {
  const model = roadmapModel(envelope);
  if (model.message) {
    body.append(empty(model.message));
    return;
  }
  for (const ledger of model.ledgers) {
    const card = element("article", "card");
    card.append(element("h2", "", ledger.heading));
    if (ledger.message) {
      card.append(notice(ledger.message));
    } else {
      sourceNotice(card, { stale_since: ledger.staleSince }, "Roadmap");
      if (ledger.jump) card.append(notice(ledger.jump));
      if (!ledger.stages.length) card.append(empty("No roadmap rows."));
      for (const stage of ledger.stages) {
        const section = element("section", "source-stage");
        section.append(element("h3", "", stage.name));
        const rows = element("ul", "source-rows");
        for (const row of stage.rows) {
          const item = element("li", "source-row");
          const header = element("div", "card-header");
          const status = element("div", "source-badges");
          const dots = element("span", "roadmap-dots", row.dots);
          dots.setAttribute("role", "img");
          dots.setAttribute("aria-label", row.steps + " of 10 steps");
          status.append(dots, badge(row.state));
          if (row.stale) status.append(badge("Stale", "warn"));
          header.append(element("strong", "", row.title), status);
          item.append(header);
          if (row.detail) item.append(element("p", "", row.detail));
          const readings = element("div", "source-badges");
          for (const label of row.evidence) readings.append(badge(label));
          if (row.live) readings.append(element("span", "number", "Live " + row.live));
          if (row.liveStale) readings.append(badge("Live data stale", "warn"));
          if (readings.hasChildNodes()) item.append(readings);
          rows.append(item);
        }
        section.append(rows);
        card.append(section);
      }
    }
    body.append(card);
  }
}

function renderPresence(body, envelope) {
  const model = presenceModel(envelope, envelope.data?.observed_at);
  if (model.message) {
    body.append(empty(model.message));
    return;
  }
  sourceNotice(body, { stale_since: model.staleSince }, "Presence");
  if (!model.hosts.length) body.append(empty("No hosts reported."));
  for (const host of model.hosts) {
    const card = element("article", "card");
    const header = element("div", "card-header");
    const status = element("div", "source-badges");
    status.append(element("span", "number", "Updated " + duration(host.age) + " ago"));
    if (host.stale) status.append(badge("Stale", "warn"));
    header.append(element("h2", "", host.name), status);
    card.append(header);
    const agents = element("ul", "source-rows");
    for (const agent of host.agents) {
      const row = element("li", "source-row");
      const summary = element("div", "card-header");
      const states = element("div", "source-badges");
      states.append(badge(agent.state));
      if (agent.stuck) states.append(badge("Stuck", "warn"));
      summary.append(element("h3", "", agent.name), states);
      row.append(summary, details([
        ["Terminal", agent.terminal],
        ["Model", agent.model],
        ["Account", agent.account],
        ["Identity check age", duration(agent.identityAge)],
        ["Last output age", duration(agent.outputAge)],
      ]));
      if (agent.meter !== null) {
        const meter = element("div", "presence-meter");
        meter.append(field("Meter", agent.meter + "%"), bar(agent.meter, 100));
        row.append(meter);
      }
      agents.append(row);
    }
    card.append(host.agents.length ? agents : empty("No agents reported."));
    body.append(card);
  }
}

function storedKey() {
  try {
    return window.sessionStorage.getItem(storageKey) ?? "";
  } catch {
    return "";
  }
}

function rememberKey(key) {
  try {
    if (key) window.sessionStorage.setItem(storageKey, key);
    else window.sessionStorage.removeItem(storageKey);
  } catch {
    // This tab can still keep the key in memory when storage is unavailable.
  }
}

function setConnection(label, live = false) {
  connection.textContent = label;
  connection.classList.toggle("live", live);
}

function stopPolling(current) {
  clearInterval(current.poll);
  clearInterval(current.countdown);
  clearTimeout(current.laneTimer);
  clearTimeout(current.questionTimer);
}

function clearSession(message = "") {
  if (session) {
    const old = session;
    session = null;
    stopPolling(old);
    clearTimeout(old.reconnect);
    old.controller.abort();
    old.socket?.close();
  }
  rememberKey("");
  for (const panel of panels.values()) {
    panel.body.replaceChildren();
    panel.status.textContent = "";
  }
  document.title = dashboardTitle;
  laneDetail.hidden = true;
  laneDetailTitle.textContent = "";
  laneSummary.replaceChildren();
  logStatus.textContent = "";
  logText.textContent = "";
  answerStatus.textContent = "";
  keyInput.value = "";
  keyStatus.textContent = message;
  dashboard.hidden = true;
  sessionTools.hidden = true;
  keyPanel.hidden = false;
}

function useKey(key) {
  if (!/^[A-Za-z0-9._~-]{24,}$/.test(key)) {
    clearSession("Enter the web access key shown by OxidePM.");
    return;
  }
  clearSession();
  rememberKey(key);
  const current = {
    key,
    controller: new AbortController(),
    inFlight: new Set(),
    queued: new Set(),
    holds: [],
    laneData: null,
    laneView: null,
    answering: false,
    socket: null,
    lanesCachedUntil: 0,
    reconnectDelay: 1000,
  };
  session = current;
  keyPanel.hidden = true;
  dashboard.hidden = false;
  sessionTools.hidden = false;
  setConnection("Connecting");
  syncLaneSelection(current);
  updatePolling(current);
  connect(current);
}

async function apiRequest(path, current, options = {}) {
  const response = await fetch(path, {
    method: options.method,
    body: options.body,
    headers: { ...options.headers, "X-API-Key": current.key },
    signal: current.controller.signal,
    credentials: "omit",
    mode: "same-origin",
    redirect: "error",
    cache: "no-store",
  });
  const data = await response.json().catch(() => null);
  const refusal = typeof data?.error === "string" ? data.error : "HTTP " + response.status;
  if (response.status === 401 && current === session) {
    clearSession(options.method === "POST" ? refusal : "The web access key was refused. Enter the current key.");
    if (!document.hidden) keyInput.focus();
  }
  if (!response.ok || data?.success === false) throw new Error(refusal);
  if (data === null) throw new Error("Invalid response from the adapter.");
  return data;
}

async function refresh(name) {
  const current = session;
  const panel = panels.get(name);
  if (!current || !panel || document.hidden) return;
  if (current.inFlight.has(name)) {
    current.queued.add(name);
    return;
  }
  current.inFlight.add(name);
  if (!panel.body.hasChildNodes()) panel.status.textContent = "Loading…";
  try {
    const data = name === "roadmap" ? await loadRoadmaps(current) : await apiRequest("/api/" + name, current);
    if (current !== session) return;
    if (name === "lanes") current.lanesCachedUntil = performance.now() + laneCacheLifetime;
    const content = document.createDocumentFragment();
    renderers.get(name)(content, data, current);
    const focused = document.activeElement;
    const focusKey = panel.body.contains(focused) ? focused.dataset.focusKey : undefined;
    panel.body.replaceChildren(content);
    if (focusKey !== undefined) {
      const target = focusTarget(panel.body, focusKey) ?? panel.body.parentElement;
      target.focus({ preventScroll: true });
      if (target instanceof HTMLInputElement && focused instanceof HTMLInputElement) {
        target.setSelectionRange(focused.selectionStart, focused.selectionEnd);
      }
    }
    panel.status.textContent = "";
  } catch {
    if (current === session) {
      panel.status.textContent = "Could not load " + name + ". Retrying…";
      if (name === "lanes" && current.laneView && !current.laneData) {
        laneSummary.replaceChildren(empty("Lane data is unavailable."));
      }
    }
  } finally {
    current.inFlight.delete(name);
    if (current.queued.delete(name) && current === session) void refresh(name);
  }
}

function refreshVisibleData() {
  void refresh("lanes");
  if (activeTab !== tabs[0]) void refresh(activeTab.getAttribute("aria-controls"));
}

function updatePolling(current) {
  stopPolling(current);
  if (document.hidden) return;
  refreshVisibleData();
  updateHoldCountdowns(current);
  current.poll = setInterval(refreshVisibleData, pollInterval);
  current.countdown = setInterval(() => updateHoldCountdowns(current), 1000);
}

function scheduleLaneRefresh(current) {
  clearTimeout(current.laneTimer);
  if (document.hidden) return;
  // A lifecycle event can arrive while the adapter still has the previous status cached.
  const delay = Math.max(laneDebounce, current.lanesCachedUntil - performance.now());
  current.laneTimer = setTimeout(() => void refresh("lanes"), delay);
}

function scheduleReconnect(current) {
  if (session !== current) return;
  setConnection("Polling");
  current.reconnect = setTimeout(() => connect(current), current.reconnectDelay);
  current.reconnectDelay = Math.min(maxReconnectDelay, current.reconnectDelay * 2);
}

function connect(current) {
  const endpoint = new URL("/ws", window.location.href);
  endpoint.protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
  let socket;
  try {
    socket = new WebSocket(endpoint, ["oxidepm.v1", "oxidepm-key." + current.key]);
  } catch {
    scheduleReconnect(current);
    return;
  }
  current.socket = socket;
  socket.addEventListener("message", event => {
    if (session !== current) return;
    let message;
    try {
      message = JSON.parse(event.data);
    } catch {
      return;
    }
    if (message?.type === "hello") {
      setConnection("Live", true);
      current.reconnectDelay = 1000;
      scheduleLaneRefresh(current);
    } else if (message?.type === "lagged" || (message?.type === "event" && message.family === "lifecycle")) {
      scheduleLaneRefresh(current);
    }
  });
  socket.addEventListener("close", () => scheduleReconnect(current));
}

function selectTab(tab) {
  if (tab === activeTab) return;
  const previousPanel = byId(activeTab.getAttribute("aria-controls"));
  previousPanel.hidden = true;
  if (previousPanel.id === "questions") clearTimeout(session?.questionTimer);
  activeTab.setAttribute("aria-selected", "false");
  activeTab.tabIndex = -1;
  activeTab = tab;
  tab.setAttribute("aria-selected", "true");
  tab.tabIndex = 0;
  const name = tab.getAttribute("aria-controls");
  byId(name).hidden = false;
  void refresh(name);
}

for (const [index, tab] of tabs.entries()) {
  tab.addEventListener("click", () => selectTab(tab));
  tab.addEventListener("keydown", event => {
    let next;
    switch (event.key) {
      case "ArrowLeft": next = (index + tabs.length - 1) % tabs.length; break;
      case "ArrowRight": next = (index + 1) % tabs.length; break;
      case "Home": next = 0; break;
      case "End": next = tabs.length - 1; break;
      default: return;
    }
    event.preventDefault();
    selectTab(tabs[next]);
    tabs[next].focus();
  });
}

byId("key-form").addEventListener("submit", event => {
  event.preventDefault();
  useKey(keyInput.value.trim());
  if (session) activeTab.focus();
});
byId("forget-key").addEventListener("click", () => {
  clearSession();
  keyInput.focus();
});
document.addEventListener("visibilitychange", () => {
  if (session) updatePolling(session);
});

byId("back-to-lanes").addEventListener("click", () => {
  if (session) openLane(session, null);
});
refreshLogsButton.addEventListener("click", () => {
  if (session?.laneView) void loadLaneLogs(session, session.laneView);
});
window.addEventListener("hashchange", () => {
  if (session) syncLaneSelection(session, true);
});

const fragment = new URLSearchParams(window.location.hash.slice(1));
if (fragment.has("key")) {
  history.replaceState(null, "", laneFragment(fragment.get("lane")));
  useKey(fragment.get("key"));
} else {
  const key = storedKey();
  if (key) useKey(key);
}
