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

const renderers = new Map([
  ["lanes", renderLanes],
  ["machine", renderMachine],
  ["agents", renderAgents],
  ["items", renderItems],
  ["questions", renderQuestions],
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
  row.append(element("span", "field-label", label), document.createTextNode(value ?? "—"));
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

function laneRow(lane) {
  const row = element("tr");
  row.setAttribute("role", "row");
  const name = element("th");
  name.scope = "row";
  name.setAttribute("role", "rowheader");
  if (lane.state !== "running") {
    name.append(element("p", "wait-reason", lane.wait_reason));
  }
  name.append(element("span", "lane-name", lane.name));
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

function renderLanes(body, data) {
  const lanes = data.lanes.slice().sort((a, b) =>
    lanePriority(a) - lanePriority(b) || a.name.localeCompare(b.name));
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
  for (const lane of lanes) rows.append(laneRow(lane));
  body.append(table);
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

function renderQuestions(body, envelope) {
  if (envelope.status !== "ok") {
    body.append(empty("Question inbox is unavailable."));
    return;
  }
  sourceNotice(body, envelope, "Questions");
  const { questions, skipped } = envelope.data;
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
      card.append(element("p", "field-label", "Decide in a terminal"), element("code", "command", question.decide_with));
    } else if (question.options.length) {
      const list = element("ul", "question-options");
      for (const option of question.options) {
        const text = option === question.recommended_default ? option + " (recommended)" : option;
        list.append(element("li", "", text));
      }
      card.append(list);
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
    socket: null,
    lanesCachedUntil: 0,
    reconnectDelay: 1000,
  };
  session = current;
  keyPanel.hidden = true;
  dashboard.hidden = false;
  sessionTools.hidden = false;
  setConnection("Connecting");
  updatePolling(current);
  connect(current);
}

async function getData(name, current) {
  const response = await fetch("/api/" + name, {
    headers: { "X-API-Key": current.key },
    signal: current.controller.signal,
    credentials: "omit",
    mode: "same-origin",
    redirect: "error",
    cache: "no-store",
  });
  if (response.status === 401 && current === session) {
    clearSession("The web access key was refused. Enter the current key.");
    if (!document.hidden) keyInput.focus();
  }
  if (!response.ok) throw new Error("HTTP " + response.status);
  return response.json();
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
    const data = await getData(name, current);
    if (current !== session) return;
    if (name === "lanes") current.lanesCachedUntil = performance.now() + laneCacheLifetime;
    const content = document.createDocumentFragment();
    renderers.get(name)(content, data, current);
    panel.body.replaceChildren(content);
    panel.status.textContent = "";
  } catch {
    if (current === session) panel.status.textContent = "Could not load " + name + ". Retrying…";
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

const fragment = new URLSearchParams(window.location.hash.slice(1));
if (fragment.has("key")) {
  history.replaceState(null, "", window.location.pathname + window.location.search);
  useKey(fragment.get("key"));
} else {
  const key = storedKey();
  if (key) useKey(key);
}
