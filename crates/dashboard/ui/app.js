"use strict";

// window.__TAURI__ is provided by Tauri (app.withGlobalTauri), so no bundler
// or npm package is needed.
const invoke = window.__TAURI__.core.invoke;

const $ = (id) => document.getElementById(id);

function formatUptime(totalSeconds) {
  const h = Math.floor(totalSeconds / 3600);
  const m = Math.floor((totalSeconds % 3600) / 60);
  const s = totalSeconds % 60;
  return h > 0 ? `${h}h ${m}m ${s}s` : m > 0 ? `${m}m ${s}s` : `${s}s`;
}

function showError(message) {
  $("details").hidden = true;
  $("message").textContent = message;
  $("message").className = "error";
}

function showStatus(status) {
  $("message").textContent = "Engine is running.";
  $("message").className = "";
  $("engine_version").textContent = status.engine_version;
  $("uptime").textContent = formatUptime(status.uptime_secs);
  $("pid").textContent = status.pid;
  $("db_schema_version").textContent = status.db_schema_version;
  $("provider_count").textContent = status.provider_count;
  $("details").hidden = false;
}

async function refresh() {
  const button = $("refresh");
  button.disabled = true;
  try {
    showStatus(await invoke("engine_status"));
  } catch (err) {
    showError(err && err.message ? err.message : String(err));
  } finally {
    button.disabled = false;
  }
}

$("refresh").addEventListener("click", refresh);
refresh();
