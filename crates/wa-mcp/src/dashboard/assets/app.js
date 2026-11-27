"use strict";

// Text from the daemon is only ever set with textContent, never as HTML.

const STATE_NAMES = {
  unlinked: "Not linked",
  linking: "Linking",
  connecting: "Connecting",
  connected: "Connected",
  reconnecting: "Reconnecting",
  logged_out: "Logged out",
  temp_banned: "Temporarily banned",
  outdated: "Outdated",
  replaced: "Replaced",
};

// Full numbers the owner chose to show, by account label.
const revealed = new Map();
let events = null;
let reloadTimer = null;
// The open pairing stream, while a number is being linked.
let pairing = null;
let accountCount = 0;

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function withCommand(parent, text, command) {
  parent.append(text);
  if (command) {
    parent.append(" ", el("code", null, command));
  }
  return parent;
}

function show(text, state, command) {
  const notice = document.getElementById("daemon");
  notice.className = "notice " + state;
  notice.textContent = "";
  withCommand(notice, text, command);
}

function ago(ms) {
  const minutes = Math.max(0, Math.floor((Date.now() - ms) / 60000));
  if (minutes < 1) return "just now";
  if (minutes < 60) return minutes + " min ago";
  if (minutes < 1440) return Math.floor(minutes / 60) + " h ago";
  return Math.floor(minutes / 1440) + " d ago";
}

function plural(n, one, many) {
  return n.toLocaleString() + " " + (n === 1 ? one : many);
}

function phoneRow(account) {
  const row = el("div", "phone");
  if (!account.phone) {
    row.append(el("span", "muted", "No number yet"));
    return row;
  }
  const full = revealed.get(account.label);
  const number = el("span", "number", full || account.phone);
  const button = el("button", "link", full ? "Hide" : "Show");
  button.type = "button";
  button.dataset.focusKey = "phone:" + account.label;
  button.setAttribute("aria-label", (full ? "Hide" : "Show") + " the full number for " + account.label);
  button.addEventListener("click", () => toggleNumber(account.label));
  row.append(number, button);
  return row;
}

async function toggleNumber(label) {
  if (revealed.has(label)) {
    revealed.delete(label);
    loadAccounts();
    return;
  }
  try {
    const response = await fetch("/api/accounts/" + encodeURIComponent(label) + "/phone", {
      credentials: "same-origin",
    });
    if (!response.ok) return;
    const body = await response.json();
    if (typeof body.phone === "string") {
      revealed.set(label, body.phone);
      loadAccounts();
    }
  } catch {
    // The daemon check reports what went wrong.
  }
}

function card(account) {
  const problem = account.attention && account.attention.tone === "problem";
  const item = el("article", "card" + (problem ? " problem" : ""));

  const head = el("header", "card-head");
  head.append(el("h2", null, account.label));
  head.append(el("span", "badge " + account.state, STATE_NAMES[account.state] || account.state));
  item.append(head);

  if (account.description) {
    item.append(el("p", "description", account.description));
  }
  item.append(phoneRow(account));

  if (account.attention) {
    const fix = el("p", "fix " + account.attention.tone);
    withCommand(fix, account.attention.message, account.attention.command);
    if (account.state === "temp_banned" && account.until_ms) {
      fix.append(" Ends " + new Date(account.until_ms).toLocaleString() + ".");
    }
    item.append(fix);
  }

  const facts = el("dl", "facts");
  const fact = (name, value) => {
    facts.append(el("dt", null, name), el("dd", null, value));
  };
  const counts = account.counts;
  if (counts) {
    fact("Chats", plural(counts.chats, "chat", "chats") + " (" + plural(counts.groups, "group", "groups") + ")");
    fact("Messages", counts.messages.toLocaleString());
    fact("Received today", counts.received_today.toLocaleString());
    if (counts.last_message_ms) fact("Last message", ago(counts.last_message_ms));
  }
  fact("Last connected", account.last_connected_ms ? ago(account.last_connected_ms) : "Never");
  if (account.undecryptable > 0) {
    fact("Undecryptable", account.undecryptable.toLocaleString());
  }
  item.append(facts);

  if (account.state === "unlinked" || account.state === "logged_out") {
    const link = el("button", "secondary", "Link this number");
    link.type = "button";
    link.dataset.focusKey = "link:" + account.label;
    link.addEventListener("click", () => openForm(account.label));
    item.append(link);
  }
  return item;
}

function emptyState() {
  const box = el("div", "empty");
  box.append(el("h2", null, "No numbers yet"));
  box.append(el("p", "muted", "Link a WhatsApp number so your agents can read and send through it."));
  const button = el("button", "primary add-number", "Add number");
  button.type = "button";
  button.dataset.focusKey = "add";
  button.addEventListener("click", () => openForm(null));
  const terminal = el("p", "hint");
  withCommand(terminal, "Or in a terminal, run", "plugboard account add <label>");
  withCommand(terminal, ", then", "plugboard login <label>");
  box.append(button, terminal);
  return box;
}

// Adding and linking a number happens in a panel outside the cards, so live
// reloads of the cards leave it alone while someone scans a code.

function linkPanel() {
  return document.getElementById("link");
}

function refreshAddButtons() {
  const open = !linkPanel().hidden;
  document.getElementById("toolbar").hidden = open || accountCount === 0 || !events;
  for (const button of document.querySelectorAll(".add-number")) {
    button.hidden = open;
  }
}

function stopPairing() {
  if (pairing) {
    pairing.close();
    pairing = null;
  }
}

// Closing the panel closes the pairing stream, which ends the pairing.
function closePanel() {
  stopPairing();
  const panel = linkPanel();
  panel.hidden = true;
  panel.replaceChildren();
  refreshAddButtons();
  loadAccounts();
}

function textInput(type, maxLength) {
  const input = document.createElement("input");
  input.type = type;
  input.maxLength = maxLength;
  input.autocomplete = "off";
  input.spellcheck = false;
  return input;
}

function field(id, name, input, hint) {
  const box = el("div", "field");
  const caption = el("label", null, name);
  caption.htmlFor = id;
  input.id = id;
  box.append(caption, input);
  if (hint) {
    const note = el("p", "hint", hint);
    note.id = id + "-hint";
    input.setAttribute("aria-describedby", note.id);
    box.append(note);
  }
  return box;
}

function modeChoice(onChange) {
  const set = el("fieldset", "modes");
  set.append(el("legend", null, "How do you want to link it?"));
  const option = (value, title, detail, checked) => {
    const row = el("label", "mode");
    const radio = document.createElement("input");
    radio.type = "radio";
    radio.name = "mode";
    radio.value = value;
    radio.checked = checked;
    radio.addEventListener("change", onChange);
    const text = el("span");
    text.append(el("strong", null, title), " ", el("span", "muted", detail));
    row.append(radio, text);
    return row;
  };
  set.append(
    option("qr", "QR code", "Scan it with WhatsApp on your phone.", true),
    option("code", "Pairing code", "Type an 8-character code into WhatsApp instead.", false),
  );
  return set;
}

function pairingPath(label) {
  return "/api/accounts/" + encodeURIComponent(label) + "/pairing";
}

// Asks the dashboard to start linking. Resolves to { label, mode } or { error }.
async function startLink(path, body) {
  try {
    const response = await fetch(path, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    if (response.status === 403) {
      return { error: "This page has expired. Run plugboard dashboard again." };
    }
    let reply = {};
    try {
      reply = await response.json();
    } catch {
      reply = {};
    }
    if (response.ok && typeof reply.label === "string") {
      return { label: reply.label, mode: reply.mode === "code" ? "code" : "qr" };
    }
    return { error: typeof reply.error === "string" ? reply.error : "That didn't work. Try again." };
  } catch {
    return { error: "The dashboard stopped. Run plugboard dashboard again." };
  }
}

// The form for a new number, or for linking `existing`, an account that was
// added but isn't linked.
function openForm(existing) {
  stopPairing();
  const form = el("form", "link-form");
  form.noValidate = true;
  const title = el("h2", null, existing ? "Link " + existing : "Add a number");
  title.id = "link-title";
  form.append(title);

  let labelInput = null;
  let descriptionInput = null;
  let phoneInput = null;
  let phoneField = null;
  const chosen = () => {
    const checked = form.querySelector("input[name=mode]:checked");
    return checked ? checked.value : "qr";
  };
  if (!existing) {
    labelInput = textInput("text", 32);
    labelInput.autocapitalize = "none";
    form.append(field(
      "link-label",
      "Label",
      labelInput,
      "A short name agents use for this number, like work or support. Lowercase letters, digits, - and _.",
    ));
    descriptionInput = textInput("text", 280);
    form.append(field(
      "link-description",
      "Description (optional)",
      descriptionInput,
      "One line telling agents what this number is for.",
    ));
  }
  form.append(modeChoice(() => {
    if (phoneField) phoneField.hidden = chosen() !== "code";
  }));
  if (existing) {
    form.append(el("p", "hint", "A pairing code is for the number already saved for " + existing + "."));
  } else {
    phoneInput = textInput("tel", 24);
    phoneInput.inputMode = "tel";
    phoneField = field(
      "link-phone",
      "Phone number",
      phoneInput,
      "The number you're linking, with its country code, like +44 7700 900123.",
    );
    phoneField.hidden = true;
    form.append(phoneField);
  }

  const problem = el("p", "error");
  problem.setAttribute("role", "alert");
  problem.hidden = true;
  const go = el("button", "primary", "Continue");
  go.type = "submit";
  const cancel = el("button", "secondary", "Cancel");
  cancel.type = "button";
  cancel.addEventListener("click", closePanel);
  const actions = el("div", "actions");
  actions.append(go, cancel);
  form.append(problem, actions);

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const mode = chosen();
    let path = "/api/accounts";
    let body;
    if (existing) {
      path = pairingPath(existing);
      body = { mode };
    } else {
      body = { label: labelInput.value.trim(), description: descriptionInput.value, mode };
      if (mode === "code") body.phone = phoneInput.value;
    }
    go.disabled = true;
    problem.hidden = true;
    const result = await startLink(path, body);
    go.disabled = false;
    if (result.label) {
      showPairing(result.label, result.mode);
    } else {
      problem.textContent = result.error;
      problem.hidden = false;
    }
  });

  const panel = linkPanel();
  panel.replaceChildren(form);
  panel.hidden = false;
  refreshAddButtons();
  (labelInput || form.querySelector("input[name=mode]")).focus();
}

// WhatsApp shows pairing codes as two groups of four.
function spaced(code) {
  return code.length === 8 && !code.includes("-") ? code.slice(0, 4) + "-" + code.slice(4) : code;
}

// Streams the QR codes or the pairing code for `label`, then how it ended.
function showPairing(label, mode) {
  stopPairing();
  const title = el("h2", null, "Link " + label);
  title.id = "link-title";
  title.tabIndex = -1;
  const status = el("p", "muted", "Starting…");
  status.setAttribute("role", "status");
  const stage = el("div", "stage");
  const actions = el("div", "actions");
  const cancel = el("button", "secondary", "Cancel");
  cancel.type = "button";
  cancel.addEventListener("click", closePanel);
  actions.append(cancel);
  const panel = linkPanel();
  panel.replaceChildren(title, status, stage, actions);
  panel.hidden = false;
  refreshAddButtons();
  title.focus();

  let finished = false;
  const finish = (message, linked) => {
    finished = true;
    stopPairing();
    stage.replaceChildren();
    status.className = linked ? "success" : "error";
    status.textContent = message;
    actions.replaceChildren();
    if (!linked) {
      const again = el("button", "primary", "Try again");
      again.type = "button";
      again.addEventListener("click", async () => {
        again.disabled = true;
        const result = await startLink(pairingPath(label), { mode });
        if (result.label) {
          showPairing(label, mode);
        } else {
          again.disabled = false;
          status.textContent = result.error;
        }
      });
      actions.append(again);
    }
    const done = el("button", linked ? "primary" : "secondary", linked ? "Done" : "Close");
    done.type = "button";
    done.addEventListener("click", closePanel);
    actions.append(done);
    loadAccounts();
  };

  const source = new EventSource(pairingPath(label));
  pairing = source;
  source.addEventListener("pairing", (event) => {
    if (finished) return;
    let data;
    try {
      data = JSON.parse(event.data);
    } catch {
      return;
    }
    if (data.kind === "qr" && typeof data.image === "string"
        && data.image.startsWith("data:image/svg+xml;base64,")) {
      const image = document.createElement("img");
      image.className = "qr";
      image.src = data.image;
      image.width = 264;
      image.height = 264;
      image.alt = "QR code to link " + label;
      status.className = "";
      status.textContent = "On your phone, open WhatsApp, go to Settings > Linked devices > Link a device, and scan this code.";
      stage.replaceChildren(image, el("p", "hint", "The code changes every few seconds until it's scanned."));
    } else if (data.kind === "code" && typeof data.code === "string") {
      status.className = "";
      status.textContent = "On your phone, open WhatsApp, go to Settings > Linked devices > Link a device > Link with phone number instead, and enter this code.";
      stage.replaceChildren(el("p", "pair-code", spaced(data.code)));
    } else if (data.kind === "linked") {
      finish("Linked. " + label + " is connecting now.", true);
    } else if (data.kind === "failed" || data.kind === "exhausted") {
      finish(typeof data.message === "string" ? data.message : "Linking didn't finish. Try again.", false);
    }
  });
  // A dropped stream can't resume: its permission to link is spent.
  source.addEventListener("error", () => {
    if (!finished) finish("Linking stopped before it finished. Try again.", false);
  });
}

async function loadAccounts() {
  const list = document.getElementById("accounts");
  try {
    const response = await fetch("/api/accounts", { credentials: "same-origin" });
    if (!response.ok) {
      list.replaceChildren();
      return;
    }
    const body = await response.json();
    const accounts = Array.isArray(body.accounts) ? body.accounts : [];
    const labels = new Set(accounts.map((a) => a.label));
    for (const label of revealed.keys()) {
      if (!labels.has(label)) revealed.delete(label);
    }
    // Live updates rebuild the cards; keep keyboard focus where it was.
    const focused = document.activeElement && document.activeElement.dataset
      ? document.activeElement.dataset.focusKey
      : undefined;
    accountCount = accounts.length;
    list.replaceChildren(...(accounts.length ? accounts.map(card) : [emptyState()]));
    refreshAddButtons();
    if (focused) {
      const again = [...list.querySelectorAll("[data-focus-key]")].find(
        (node) => node.dataset.focusKey === focused,
      );
      if (again) again.focus();
    }
  } catch {
    // The daemon check reports what went wrong.
  }
}

// Many events can arrive together; one reload covers them.
function scheduleReload() {
  if (reloadTimer) return;
  reloadTimer = setTimeout(() => {
    reloadTimer = null;
    loadAccounts();
  }, 150);
}

function openEvents() {
  if (events) return;
  events = new EventSource("/api/events");
  events.addEventListener("open", scheduleReload);
  events.addEventListener("account", scheduleReload);
  events.addEventListener("error", () => {
    // A refused stream doesn't retry; the daemon check reopens it.
    if (events && events.readyState === EventSource.CLOSED) {
      events = null;
    }
  });
}

function closeEvents() {
  if (events) {
    events.close();
    events = null;
  }
}

async function checkDaemon() {
  try {
    const response = await fetch("/api/daemon", { credentials: "same-origin" });
    if (response.status === 403) {
      closeEvents();
      show("This page has expired. Run", "down", "plugboard dashboard");
      return;
    }
    const body = await response.json();
    if (body.running) {
      show("Connected to the Plugboard daemon.", "ok");
      if (!events) {
        openEvents();
        loadAccounts();
      }
    } else {
      closeEvents();
      accountCount = 0;
      document.getElementById("accounts").replaceChildren();
      refreshAddButtons();
      show("The Plugboard daemon isn't running. Start it with", "down", "plugboard install");
    }
  } catch {
    closeEvents();
    show("The dashboard stopped. Run", "down", "plugboard dashboard");
  }
}

document.getElementById("add").addEventListener("click", () => openForm(null));
checkDaemon();
setInterval(checkDaemon, 10000);
// Keeps "min ago" times current between events.
setInterval(() => {
  if (events) loadAccounts();
}, 60000);
