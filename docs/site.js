// Draws each chart from the table inside its figure, so a number is written
// once. Without this script the tables are shown as they are.
const el = (tag, cls, text) => {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text !== undefined) node.textContent = text;
  return node;
};
const number = (text) => Number(text.replace(/[^\d.]/g, ""));
const words = (cell) => cell.textContent.trim();

const tip = el("div");
tip.id = "tip";
tip.hidden = true;
document.body.append(tip);
const hide = () => { tip.hidden = true; };
addEventListener("scroll", hide, { passive: true });
addEventListener("keydown", (event) => { if (event.key === "Escape") hide(); });

function explain(mark, text) {
  mark.classList.add("mark");
  mark.tabIndex = 0;
  mark.setAttribute("role", "img");
  mark.setAttribute("aria-label", text);
  const show = () => {
    tip.textContent = text;
    tip.hidden = false;
    const at = mark.getBoundingClientRect();
    const left = at.left + at.width / 2 - tip.offsetWidth / 2;
    tip.style.left = `${Math.max(8, Math.min(left, innerWidth - tip.offsetWidth - 8))}px`;
    tip.style.top = `${at.top > tip.offsetHeight + 12 ? at.top - tip.offsetHeight - 6 : at.bottom + 6}px`;
  };
  mark.addEventListener("pointerenter", show);
  mark.addEventListener("focus", show);
  mark.addEventListener("pointerleave", hide);
  mark.addEventListener("blur", hide);
}

function row(label) {
  const line = el("div", "row");
  const plot = el("div", "plot");
  line.append(el("div", "lab", label), plot);
  return [line, plot];
}

const draw = {
  // One panel for each column named in data-columns, each with its own scale.
  bars(figure, heads, rows) {
    const panels = el("div", "panels");
    for (const column of figure.dataset.columns.split(",").map(Number)) {
      const panel = el("div", "panel");
      panel.append(el("p", "", heads[column]));
      const most = Math.max(...rows.map((cells) => number(words(cells[column]))));
      for (const cells of rows) {
        const [line, plot] = row(words(cells[0]));
        const value = words(cells[column]);
        const fill = el("div", "fill");
        fill.style.width = `calc((100% - 4.5rem) * ${number(value) / most})`;
        explain(fill, `${words(cells[0])}: ${value}, ${heads[column].toLowerCase()}`);
        plot.append(fill, el("span", "val", value));
        panel.append(line);
      }
      panels.append(panel);
    }
    return [panels];
  },
  // Column 1 out of column 2.
  share(figure, heads, rows) {
    const body = el("div", "share");
    for (const cells of rows) {
      const [line, plot] = row(words(cells[0]));
      const text = `${words(cells[1])} of ${words(cells[2])}`;
      const rail = el("div", "rail");
      const fill = el("div", "fill");
      fill.style.width = `${(100 * number(words(cells[1]))) / number(words(cells[2]))}%`;
      rail.append(fill);
      explain(rail, `${words(cells[0])}: ${text}`);
      plot.append(rail, el("span", "val", text));
      body.append(line);
    }
    return [body];
  },
  // Column 1 names the series; column 2 holds "first / second" run.
  dots(figure, heads, rows) {
    const [low, high] = [3000, 300000];
    const at = (value) => (100 * Math.log(value / low)) / Math.log(high / low);
    const colours = { off: "var(--s2)", on: "var(--s1)" };
    const key = el("div", "key");
    for (const [name, colour] of Object.entries(colours)) {
      const item = el("span");
      const dot = el("i");
      dot.style.background = colour;
      item.append(dot, `Index ${name}`);
      key.append(item);
    }
    const body = el("div", "dots");
    const plots = new Map();
    for (const cells of rows) {
      const task = words(cells[0]);
      if (!plots.has(task)) {
        const [line, plot] = row(task);
        plots.set(task, plot);
        body.append(line);
      }
      const series = words(cells[1]);
      words(cells[2]).split("/").forEach((value, run) => {
        const dot = el("div", "dot");
        dot.style.left = `${at(number(value))}%`;
        dot.style.setProperty("--c", colours[series]);
        explain(dot, `Index ${series}, run ${run + 1}: ${value.trim()} input tokens`);
        plots.get(task).append(dot);
      });
    }
    const [line, axis] = row("");
    axis.className = "axis";
    for (const [value, text] of [[3000, "3K"], [10000, "10K"], [30000, "30K"], [100000, "100K"], [300000, "300K"]]) {
      const tick = el("span", "", text);
      tick.style.left = `${at(value)}%`;
      axis.append(tick);
    }
    body.append(line);
    return [key, body];
  },
};

for (const figure of document.querySelectorAll("figure[data-chart]")) {
  const table = figure.querySelector("table");
  const heads = [...table.tHead.rows[0].cells].map(words);
  const rows = [...table.tBodies[0].rows].map((line) => [...line.cells]);
  const holder = table.parentElement;
  const details = el("details");
  details.append(el("summary", "", "Show the table"));
  holder.before(...draw[figure.dataset.chart](figure, heads, rows), details);
  details.append(holder);
}

// The session on the front page, at the speed it ran.
const play = document.querySelector("#play");
if (play) {
  const wait = document.querySelector(".run .wait");
  const own = document.querySelector(".run .own");
  const label = play.textContent;
  const total = 10.55;
  let started = null;
  const reset = () => {
    started = null;
    wait.style.transform = "";
    own.style.visibility = "";
    play.textContent = label;
  };
  const frame = (now) => {
    if (started === null) return;
    const seconds = (now - started) / 1000;
    if (seconds >= total) return reset();
    wait.style.transform = `scaleX(${Math.min(seconds / 10.5, 1)})`;
    own.style.visibility = seconds >= 10.5 ? "" : "hidden";
    play.textContent = `Stop at ${Math.max(seconds, 0).toFixed(1)} s`;
    requestAnimationFrame(frame);
  };
  play.hidden = false;
  play.addEventListener("click", () => {
    if (started !== null) return reset();
    started = performance.now();
    requestAnimationFrame(frame);
  });
}

// Buttons that copy the command beside them.
for (const box of document.querySelectorAll(".copy")) {
  const button = box.querySelector("button");
  button.hidden = !navigator.clipboard;
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(box.querySelector("code").textContent);
      button.textContent = "Copied";
    } catch {
      button.textContent = "Not copied";
    }
    setTimeout(() => { button.textContent = "Copy"; }, 2000);
  });
}

// The example session: the command is typed, then the output appears line by
// line. It keeps its full height, and it stands still for reduced motion.
const demo = document.querySelector("#demo");
if (demo && !matchMedia("(prefers-reduced-motion: reduce)").matches) {
  const replay = demo.querySelector("button");
  const [command, ...output] = demo.querySelectorAll("pre span");
  const text = command.textContent;
  const rest = el("span", "off");
  let round = 0;
  const wait = (ms) => new Promise((done) => { setTimeout(done, ms); });
  const perform = async () => {
    const mine = ++round;
    for (const line of output) line.classList.add("off");
    for (let end = 0; end <= text.length; end++) {
      if (mine !== round) return;
      rest.textContent = text.slice(end);
      command.replaceChildren(text.slice(0, end), rest);
      await wait(28);
    }
    for (const line of output) {
      await wait(line.textContent.includes("{") || line.className.includes("say") ? 900 : 350);
      if (mine !== round) return;
      line.classList.remove("off");
    }
  };
  replay.hidden = false;
  replay.addEventListener("click", perform);
  new IntersectionObserver(([entry], watcher) => {
    if (!entry.isIntersecting) return;
    watcher.disconnect();
    perform();
  }, { threshold: 0.3 }).observe(demo);
}

// Buttons that move the row of build steps.
const steps = document.querySelector(".steps");
if (steps) {
  const [back, on] = document.querySelectorAll(".move button");
  const update = () => {
    back.disabled = steps.scrollLeft < 4;
    on.disabled = steps.scrollLeft + steps.clientWidth > steps.scrollWidth - 4;
  };
  const move = (way) => {
    const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
    steps.scrollBy({ left: way * steps.clientWidth * 0.8, behavior: still ? "auto" : "smooth" });
  };
  back.hidden = on.hidden = false;
  back.addEventListener("click", () => move(-1));
  on.addEventListener("click", () => move(1));
  steps.addEventListener("scroll", update, { passive: true });
  addEventListener("resize", update);
  update();
}
