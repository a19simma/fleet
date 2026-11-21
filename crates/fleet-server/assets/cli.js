"use strict";

const link = document.getElementById("callback");
const status = document.getElementById("status");

function target() {
  if (!link) {
    return null;
  }
  let url;
  try {
    url = new URL(link.href);
  } catch {
    return null;
  }
  const port = Number(url.port);
  if (
    url.protocol !== "http:" ||
    url.hostname !== "127.0.0.1" ||
    url.pathname !== "/callback" ||
    !Number.isInteger(port) ||
    port < 1024 ||
    port > 65535
  ) {
    return null;
  }
  return url.href;
}

const href = target();
if (href) {
  if (status) {
    status.textContent = "Sent to the CLI. Check your terminal. You can close this tab.";
  }
  location.assign(href);
}
