const CHAR_MS = 22;
const TICK_MS = 40;
const LEAD_IN_MS = 400;
const demo = document.querySelector(".demo");
const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");

function scene(root) {
  const lines = [...root.querySelectorAll(".ln")].map((line) => {
    const typed = line.querySelector("[data-type]");
    const text = typed ? typed.textContent : "";
    const shown = document.createTextNode(text);
    const rest = document.createElement("span");
    rest.className = "rest";
    if (typed) typed.replaceChildren(shown, rest);
    return { line, at: Number(line.dataset.at) + LEAD_IN_MS, typed, text, shown, rest };
  });
  const end = Math.max(...lines.map(({ at, text }) => at + text.length * CHAR_MS));
  const draw = (now) => {
    for (const { line, at, typed, text, shown, rest } of lines) {
      line.classList.toggle("hide", now < at);
      if (!typed) continue;
      const count = Math.max(0, Math.min(text.length, Math.floor((now - at) / CHAR_MS)));
      shown.data = text.slice(0, count);
      rest.textContent = text.slice(count);
      line.classList.toggle("typing", count < text.length);
    }
  };
  return { draw, end };
}

function player({ draw, end }) {
  let now = end;
  let timer = null;
  let paused = false;
  const stop = () => {
    clearInterval(timer);
    timer = null;
  };
  const tick = () => {
    if (paused) return;
    now += TICK_MS;
    draw(now);
    if (now >= end) stop();
  };
  return {
    play() {
      stop();
      now = 0;
      draw(now);
      timer = setInterval(tick, TICK_MS);
    },
    rewind() {
      now = 0;
      draw(now);
    },
    pause() { paused = true; },
    resume() { paused = false; },
  };
}

function start() {
  const panes = demo.querySelector(".panes");
  const replay = demo.querySelector(".replay");
  const control = player(scene(panes));
  panes.addEventListener("mouseenter", control.pause);
  panes.addEventListener("mouseleave", () => { if (!panes.contains(document.activeElement)) control.resume(); });
  panes.addEventListener("focusin", control.pause);
  panes.addEventListener("focusout", () => { if (!panes.matches(":hover")) control.resume(); });
  control.rewind();
  const observer = new IntersectionObserver((entries) => {
    if (!entries.some((entry) => entry.isIntersecting)) return;
    observer.disconnect();
    control.play();
  }, { threshold: 0.35 });
  observer.observe(panes);
  replay.addEventListener("click", () => {
    observer.disconnect();
    control.play();
  });
  replay.hidden = false;
}

if (demo && !reducedMotion.matches && "IntersectionObserver" in window) start();
