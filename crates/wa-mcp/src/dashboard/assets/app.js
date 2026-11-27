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
// The one editor open on a card: { label, kind, alias }. While it's open,
// live reloads leave that card's node alone, so typing isn't lost.
let editor = null;
// True while an edit is being sent, so Escape doesn't close it midway.
let busy = false;
// The latest cards and aliases, by account label.
const accountsByLabel = new Map();
let aliasesByAccount = new Map();
// A line to show on a card after a change, by account label.
const notes = new Map();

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

function editing(label, kind) {
  return editor !== null && editor.label === label && editor.kind === kind;
}

function linkButton(text, focusKey, ariaLabel, onClick) {
  const button = el("button", "link", text);
  button.type = "button";
  button.dataset.focusKey = focusKey;
  if (ariaLabel) button.setAttribute("aria-label", ariaLabel);
  button.addEventListener("click", onClick);
  return button;
}

function card(account) {
  const problem = account.attention && account.attention.tone === "problem";
  const item = el("article", "card" + (problem ? " problem" : ""));
  item.dataset.label = account.label;

  const head = el("header", "card-head");
  const name = el("div", "name");
  name.append(el("h2", null, account.label));
  if (!editing(account.label, "rename")) {
    name.append(linkButton("Rename", "rename:" + account.label, "Rename " + account.label,
      () => openEditor(account.label, "rename")));
  }
  head.append(name);
  head.append(el("span", "badge " + account.state, STATE_NAMES[account.state] || account.state));
  item.append(head);
  if (editing(account.label, "rename")) item.append(renameEditor(account));

  if (notes.has(account.label)) {
    const note = el("p", "note success", notes.get(account.label));
    note.setAttribute("role", "status");
    item.append(note);
  }

  if (editing(account.label, "description")) {
    item.append(descriptionEditor(account));
  } else {
    const row = el("div", "description-row");
    row.append(account.description
      ? el("p", "description", account.description)
      : el("p", "description muted", "No description."));
    row.append(linkButton(account.description ? "Edit" : "Add", "describe:" + account.label,
      (account.description ? "Edit" : "Add") + " the description for " + account.label,
      () => openEditor(account.label, "description")));
    item.append(row);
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
  item.append(aliasSection(account));
  return item;
}

// Sends one change. Resolves to { reply } or { error }.
async function send(method, path, body) {
  try {
    const init = { method, credentials: "same-origin", headers: {} };
    if (body !== undefined) {
      init.headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(body);
    }
    const response = await fetch(path, init);
    if (response.status === 403) {
      return { error: "This page has expired. Run plugboard dashboard again." };
    }
    let reply = {};
    try {
      reply = await response.json();
    } catch {
      reply = {};
    }
    if (response.ok) return { reply };
    return { error: typeof reply.error === "string" ? reply.error : "That didn't work. Try again." };
  } catch {
    return { error: "The dashboard stopped. Run plugboard dashboard again." };
  }
}

function accountPath(label) {
  return "/api/accounts/" + encodeURIComponent(label);
}

function aliasPath(label, alias) {
  const path = "/api/aliases/" + encodeURIComponent(label);
  return alias === undefined ? path : path + "/" + encodeURIComponent(alias);
}

function cardNode(label) {
  return [...document.querySelectorAll("#accounts .card")].find((node) => node.dataset.label === label);
}

// Redraws one card from the latest data, for opening or leaving an editor.
function redrawCard(label) {
  const account = accountsByLabel.get(label);
  const node = cardNode(label);
  if (!account || !node) return null;
  const fresh = card(account);
  node.replaceWith(fresh);
  return fresh;
}

function openEditor(label, kind, alias) {
  if (busy) return;
  const previous = editor;
  editor = { label, kind, alias };
  notes.delete(label);
  if (previous && previous.label !== label) redrawCard(previous.label);
  const node = redrawCard(label);
  // Removing starts on Keep, so Enter never removes by accident.
  const first = node && node.querySelector(".editor input, .confirm button.secondary");
  if (first) first.focus();
}

// Closes the editor. `focusKey` names the control to focus afterwards.
function closeEditor(focusKey) {
  editor = null;
  busy = false;
  loadAccounts(focusKey);
}

// A small form inside a card: one text field, an error line, and buttons.
// `submit(value, status)` resolves to an error message, or null when done.
function inlineForm({ id, caption, value, maxLength, hint, action, submit, cancelKey }) {
  const form = el("form", "editor");
  form.noValidate = true;
  const input = textInput("text", maxLength);
  input.value = value || "";
  input.autocapitalize = "none";
  form.append(field(id, caption, input, hint));
  const status = el("p", "hint");
  status.setAttribute("role", "status");
  status.hidden = true;
  const problem = el("p", "error");
  problem.setAttribute("role", "alert");
  problem.hidden = true;
  const go = el("button", "primary", action);
  go.type = "submit";
  const cancel = el("button", "secondary", "Cancel");
  cancel.type = "button";
  cancel.addEventListener("click", () => closeEditor(cancelKey));
  const actions = el("div", "actions");
  actions.append(go, cancel);
  form.append(status, problem, actions);
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (busy) return;
    busy = true;
    problem.hidden = true;
    input.disabled = go.disabled = cancel.disabled = true;
    const error = await submit(input.value, status);
    busy = false;
    if (error === null) return;
    status.hidden = true;
    input.disabled = go.disabled = cancel.disabled = false;
    problem.textContent = error;
    problem.hidden = false;
    input.focus();
  });
  return form;
}

function descriptionEditor(account) {
  return inlineForm({
    id: "describe-" + account.label,
    caption: "Description",
    value: account.description,
    maxLength: 280,
    hint: "One line telling agents what this number is for. Leave it empty to remove it.",
    action: "Save",
    cancelKey: "describe:" + account.label,
    submit: async (value) => {
      const text = value.trim();
      const result = await send("PATCH", accountPath(account.label), { description: text === "" ? null : text });
      if (result.error) return result.error;
      notes.set(account.label, text === "" ? "Description removed." : "Description saved.");
      closeEditor("describe:" + account.label);
      return null;
    },
  });
}

function renameEditor(account) {
  const old = account.label;
  return inlineForm({
    id: "rename-" + old,
    caption: "New label",
    value: old,
    maxLength: 32,
    hint: "Agents and connected projects follow the new label. Your Mac asks for Touch ID first.",
    action: "Rename",
    cancelKey: "rename:" + old,
    submit: async (value, status) => {
      status.textContent = "Approve the Touch ID prompt on your Mac to rename " + old + ".";
      status.hidden = false;
      const result = await send("PATCH", accountPath(old), { label: value.trim() });
      if (result.error) {
        // Reload the other cards: a timed-out prompt may still be approved.
        loadAccounts();
        return result.error;
      }
      const label = typeof result.reply.label === "string" ? result.reply.label : value.trim();
      if (revealed.has(old)) {
        revealed.set(label, revealed.get(old));
        revealed.delete(old);
      }
      notes.set(label, "Renamed from " + old + ". Agents now use " + label + ".");
      closeEditor("rename:" + label);
      return null;
    },
  });
}

// How a chat reads on the page: its name, its masked number, or what it is.
// Unnamed groups in the picker show the end of their ID, so two of them
// can be told apart.
function chatTitle(chat) {
  let unnamed = chat.is_group ? "Unnamed group" : "Unnamed chat";
  if (typeof chat.id === "string") {
    const user = chat.id.split("@")[0];
    if (user.length > 4) unnamed += " ending " + user.slice(-4);
  }
  const title = chat.name || chat.number || unnamed;
  return chat.is_group && chat.name ? title + " (group)" : title;
}

function aliasRow(label, alias) {
  const row = el("li", "alias");
  const key = label + "/" + alias.alias;
  if (editor && editor.label === label && editor.alias === alias.alias && editor.kind === "alias-rename") {
    row.append(inlineForm({
      id: "alias-rename-" + label + "-" + alias.alias,
      caption: "Rename " + key,
      value: alias.alias,
      maxLength: 32,
      hint: "It keeps naming " + chatTitle(alias) + ".",
      action: "Rename",
      cancelKey: "alias-rename:" + key,
      submit: async (value) => {
        const result = await send("PATCH", aliasPath(label, alias.alias), { alias: value.trim() });
        if (result.error) return result.error;
        notes.set(label, "Renamed " + key + " to " + label + "/" + result.reply.alias + ".");
        closeEditor("alias-rename:" + label + "/" + result.reply.alias);
        return null;
      },
    }));
    return row;
  }
  const what = el("span", "alias-name");
  what.append(el("code", null, key), " ", el("span", "muted", chatTitle(alias)));
  row.append(what);
  if (editor && editor.label === label && editor.alias === alias.alias && editor.kind === "alias-remove") {
    const confirm = el("div", "editor confirm");
    const problem = el("p", "error");
    problem.setAttribute("role", "alert");
    problem.hidden = true;
    const remove = el("button", "primary", "Remove");
    remove.type = "button";
    const keep = el("button", "secondary", "Keep");
    keep.type = "button";
    keep.addEventListener("click", () => closeEditor("alias-remove:" + key));
    remove.addEventListener("click", async () => {
      if (busy) return;
      busy = true;
      remove.disabled = keep.disabled = true;
      const result = await send("DELETE", aliasPath(label, alias.alias));
      busy = false;
      if (result.error) {
        remove.disabled = keep.disabled = false;
        problem.textContent = result.error;
        problem.hidden = false;
        return;
      }
      notes.set(label, "Removed " + key + ". Agents can no longer use that name.");
      closeEditor("add-alias:" + label);
    });
    const actions = el("div", "actions");
    actions.append(remove, keep);
    confirm.append(el("p", "hint", "Agents using " + key + " will get an unknown alias error."), problem, actions);
    row.append(confirm);
    return row;
  }
  const buttons = el("span", "alias-actions");
  buttons.append(
    linkButton("Rename", "alias-rename:" + key, "Rename the alias " + key,
      () => openEditor(label, "alias-rename", alias.alias)),
    linkButton("Remove", "alias-remove:" + key, "Remove the alias " + key,
      () => openEditor(label, "alias-remove", alias.alias)),
  );
  row.append(buttons);
  return row;
}

// Picks a chat on `label` and names it.
function aliasPicker(label) {
  const form = el("form", "editor picker");
  form.noValidate = true;
  const search = textInput("search", 64);
  form.append(field("alias-search-" + label, "Find a chat", search, "Search by name or number."));
  const results = el("ul", "chats");
  results.setAttribute("aria-label", "Chats on " + label);
  const more = el("p", "hint");
  more.hidden = true;
  form.append(results, more);
  const name = textInput("text", 32);
  name.autocapitalize = "none";
  form.append(field("alias-name-" + label, "Alias", name,
    "Lowercase letters, digits, and hyphens, starting with a letter. Agents write it as " + label + "/name."));
  const problem = el("p", "error");
  problem.setAttribute("role", "alert");
  problem.hidden = true;
  const go = el("button", "primary", "Add alias");
  go.type = "submit";
  go.disabled = true;
  const cancel = el("button", "secondary", "Cancel");
  cancel.type = "button";
  cancel.addEventListener("click", () => closeEditor("add-alias:" + label));
  const actions = el("div", "actions");
  actions.append(go, cancel);
  form.append(problem, actions);

  let chosen = null;
  let searchTimer = null;
  let searchId = 0;
  const showChats = (chats, hasMore) => {
    results.replaceChildren();
    if (chats.length === 0) {
      results.append(el("li", "hint", "No chats match. Only chats Plugboard has already seen can have an alias."));
    }
    for (const chat of chats) {
      const item = el("li");
      const button = el("button", "choice");
      button.type = "button";
      button.setAttribute("aria-pressed", String(chosen === chat.id));
      button.append(el("span", null, chatTitle(chat)));
      if (chat.alias) {
        button.disabled = true;
        button.append(" ", el("span", "muted", "already " + label + "/" + chat.alias));
      }
      button.addEventListener("click", () => {
        chosen = chat.id;
        for (const other of results.querySelectorAll("button.choice")) {
          other.setAttribute("aria-pressed", String(other === button));
        }
        go.disabled = false;
        name.focus();
      });
      item.append(button);
      results.append(item);
    }
    more.textContent = "Showing the first " + chats.length + ". Search to narrow it down.";
    more.hidden = !hasMore;
  };
  const find = async () => {
    const id = ++searchId;
    const query = new URLSearchParams({ account: label });
    if (search.value.trim()) query.set("q", search.value.trim());
    try {
      const response = await fetch("/api/chats?" + query.toString(), { credentials: "same-origin" });
      const body = await response.json();
      if (id !== searchId) return;
      if (!response.ok) {
        problem.textContent = typeof body.error === "string" ? body.error : "Couldn't load chats.";
        problem.hidden = false;
        return;
      }
      problem.hidden = true;
      showChats(Array.isArray(body.chats) ? body.chats : [], body.more === true);
    } catch {
      // The daemon check reports what went wrong.
    }
  };
  search.addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(find, 250);
  });
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (busy) return;
    if (!chosen) {
      problem.textContent = "Pick a chat from the list.";
      problem.hidden = false;
      return;
    }
    busy = true;
    go.disabled = cancel.disabled = true;
    problem.hidden = true;
    const result = await send("POST", aliasPath(label), { alias: name.value.trim(), chat: chosen });
    busy = false;
    if (result.error) {
      go.disabled = cancel.disabled = false;
      problem.textContent = result.error;
      problem.hidden = false;
      name.focus();
      return;
    }
    notes.set(label, "Added " + label + "/" + result.reply.alias + ". Agents can use it as a chat now.");
    closeEditor("add-alias:" + label);
  });
  find();
  return form;
}

function aliasSection(account) {
  const label = account.label;
  const box = el("section", "aliases");
  box.setAttribute("aria-label", "Chat aliases on " + label);
  box.append(el("h3", null, "Chat aliases"));
  const list = aliasesByAccount.get(label) || [];
  if (list.length) {
    const rows = el("ul", "alias-list");
    for (const alias of list) rows.append(aliasRow(label, alias));
    box.append(rows);
  }
  if (editing(label, "alias-add")) {
    box.append(aliasPicker(label));
  } else {
    if (!list.length) {
      box.append(el("p", "hint", "None yet. An alias lets agents name a chat, like " + label + "/lead-ravi."));
    }
    box.append(linkButton("Add alias", "add-alias:" + label, "Add a chat alias on " + label,
      () => openEditor(label, "alias-add")));
  }
  return box;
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

async function loadAliases() {
  try {
    const response = await fetch("/api/aliases", { credentials: "same-origin" });
    if (!response.ok) return;
    const body = await response.json();
    const byAccount = new Map();
    for (const alias of Array.isArray(body.aliases) ? body.aliases : []) {
      if (!byAccount.has(alias.account)) byAccount.set(alias.account, []);
      byAccount.get(alias.account).push(alias);
    }
    for (const list of byAccount.values()) list.sort((a, b) => a.alias.localeCompare(b.alias));
    aliasesByAccount = byAccount;
  } catch {
    // Keep the last list; the daemon check reports what went wrong.
  }
}

// Rebuilds the cards. `focusKey` names a control to focus afterwards.
async function loadAccounts(focusKey) {
  const list = document.getElementById("accounts");
  try {
    const [response] = await Promise.all([
      fetch("/api/accounts", { credentials: "same-origin" }),
      loadAliases(),
    ]);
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
    for (const label of notes.keys()) {
      if (!labels.has(label)) notes.delete(label);
    }
    accountsByLabel.clear();
    for (const account of accounts) accountsByLabel.set(account.label, account);
    if (editor && !labels.has(editor.label) && !busy) editor = null;
    // Live updates rebuild the cards; keep keyboard focus where it was.
    const focused = focusKey || (document.activeElement && document.activeElement.dataset
      ? document.activeElement.dataset.focusKey
      : undefined);
    accountCount = accounts.length;
    // The card being edited keeps its node, and the node never leaves the
    // page, so what's typed and the keyboard focus both survive.
    const kept = editor ? cardNode(editor.label) : null;
    if (kept) {
      for (const child of [...list.children]) {
        if (child !== kept) child.remove();
      }
      let before = true;
      for (const account of accounts) {
        if (account.label === editor.label) {
          before = false;
        } else if (before) {
          list.insertBefore(card(account), kept);
        } else {
          list.append(card(account));
        }
      }
    } else {
      list.replaceChildren(...(accounts.length ? accounts.map(card) : [emptyState()]));
    }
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
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && editor && !busy) {
    const key = editor.kind === "description" ? "describe:" + editor.label
      : editor.kind === "rename" ? "rename:" + editor.label
      : "add-alias:" + editor.label;
    closeEditor(key);
  }
});
checkDaemon();
setInterval(checkDaemon, 10000);
// Keeps "min ago" times current between events.
setInterval(() => {
  if (events) loadAccounts();
}, 60000);
