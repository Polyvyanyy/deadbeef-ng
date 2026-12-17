"use strict";

const token = document.getElementById("token");
const status = document.getElementById("status");
const controls = document.getElementById("controls");
const connect = document.getElementById("connect");
const position = document.getElementById("position");
const seek = document.getElementById("seek");
const command = document.getElementById("command");
const details = document.getElementById("details");
let socket;
let last = 0;

function send(command) {
  const now = Date.now();
  if (socket?.readyState === WebSocket.OPEN && !controls.disabled && now - last >= 250) {
    last = now;
    socket.send(command);
  }
}

connect.onclick = () => {
  let secret = token.value;
  if (!/^[0-9a-f]{64}$/i.test(secret)) {
    status.textContent = "Enter the 64-digit remote token.";
    return;
  }
  token.value = "";
  connect.disabled = true;
  socket = new WebSocket("ws://" + location.host + "/control");
  socket.onopen = () => {
    socket.send("auth " + secret);
    secret = "";
  };
  socket.onmessage = (message) => {
    const reply = JSON.parse(message.data);
    if (reply.authenticated) {
      controls.disabled = false;
      status.textContent = "Connected";
      send("status");
    } else if (reply.error) {
      status.textContent = reply.error;
    } else if (reply.nowplaying !== undefined) {
      details.textContent = reply.nowplaying || "Nothing playing";
    } else if (reply.playlists || reply.queue) {
      details.textContent = JSON.stringify(reply.playlists || reply.queue, null, 2);
    } else {
      const show = (value) => typeof value === "number" ? value.toFixed(1) + " s" : "unknown";
      status.textContent = reply.state + " · " + show(reply.position) + " / " + show(reply.duration);
      seek.disabled = !reply.seekable;
    }
  };
  socket.onclose = () => {
    secret = "";
    status.textContent = "Disconnected";
    controls.disabled = true;
    connect.disabled = false;
  };
};
document.querySelectorAll("[data-command]").forEach((button) => {
  button.onclick = () => send(button.dataset.command);
});
seek.onclick = () => {
  if (position.value !== "" && position.checkValidity()) send("seek " + position.value);
};
document.getElementById("send-command").onclick = () => {
  if (command.value.trim()) send(command.value.trim());
};
command.onkeydown = (event) => {
  if (event.key === "Enter") document.getElementById("send-command").click();
};
setInterval(() => send("status"), 1500);
