"use strict";

// Text from the daemon is only ever set with textContent, never as HTML.

function show(text, state, command) {
  const el = document.getElementById("daemon");
  el.className = "notice " + state;
  el.textContent = text;
  if (command) {
    const code = document.createElement("code");
    code.textContent = command;
    el.append(" ", code);
  }
}

async function checkDaemon() {
  try {
    const response = await fetch("/api/daemon", { credentials: "same-origin" });
    if (response.status === 403) {
      show("This page has expired. Run", "down", "wa-mcp dashboard");
      return;
    }
    const body = await response.json();
    if (body.running) {
      show("Connected to the wa-mcp daemon.", "ok");
    } else {
      show("The wa-mcp daemon isn't running. Start it with", "down", "wa-mcp install");
    }
  } catch {
    show("The dashboard stopped. Run", "down", "wa-mcp dashboard");
  }
}

checkDaemon();
setInterval(checkDaemon, 10000);
