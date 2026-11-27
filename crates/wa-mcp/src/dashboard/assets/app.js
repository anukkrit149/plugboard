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
// Whether the owner opened the "Add number" steps, so a refresh keeps them.
let showSteps = false;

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
  return item;
}

function emptyState() {
  const box = el("div", "empty");
  box.append(el("h2", null, "No numbers yet"));
  box.append(el("p", "muted", "Link a WhatsApp number so your agents can read and send through it."));
  const steps = el("p", "steps");
  steps.hidden = !showSteps;
  withCommand(steps, "Linking from this page is coming soon. For now, in a terminal run", "wa-mcp account add <label>");
  withCommand(steps, ", then", "wa-mcp login <label>");
  const button = el("button", "primary", "Add number");
  button.type = "button";
  button.hidden = showSteps;
  button.addEventListener("click", () => {
    showSteps = true;
    steps.hidden = false;
    button.hidden = true;
  });
  box.append(button, steps);
  return box;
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
    list.replaceChildren(...(accounts.length ? accounts.map(card) : [emptyState()]));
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
      show("This page has expired. Run", "down", "wa-mcp dashboard");
      return;
    }
    const body = await response.json();
    if (body.running) {
      show("Connected to the wa-mcp daemon.", "ok");
      if (!events) {
        openEvents();
        loadAccounts();
      }
    } else {
      closeEvents();
      document.getElementById("accounts").replaceChildren();
      show("The wa-mcp daemon isn't running. Start it with", "down", "wa-mcp install");
    }
  } catch {
    closeEvents();
    show("The dashboard stopped. Run", "down", "wa-mcp dashboard");
  }
}

checkDaemon();
setInterval(checkDaemon, 10000);
// Keeps "min ago" times current between events.
setInterval(() => {
  if (events) loadAccounts();
}, 60000);
