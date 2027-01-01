// The name on the front page: solid letters made of straight strokes, drawn
// by ordered dithering on a grid of 140 by 58 cells, five cells to a stroke.
// The browser enlarges the cells. Colours go from white to black in order.
{
  const canvas = document.querySelector("#name");
  const pause = document.querySelector("#pause");
  const pen = canvas.getContext("2d");
  const { width, height } = canvas;
  const colours = [[255, 255, 255], [255, 200, 0], [255, 122, 0], [225, 6, 0], [0, 0, 0]];
  const order = [[0, 2], [3, 1]];
  // An 8 by 8 Bayer matrix, as thresholds between 0 and 1.
  const threshold = (x, y) => {
    let value = 0;
    for (let bit = 0; bit < 3; bit++) value = value * 4 + order[(y >> bit) & 1][(x >> bit) & 1];
    return (value + 0.5) / 64;
  };

  // Each letter: its width, then boxes [left, right, top, bottom] in strokes.
  // Small letters stand between 0 and 5, and y points down.
  const letters = [
    [5, [0, 5, 0, 1], [0, 1, 0, 5], [2, 3, 0, 5], [4, 5, 0, 5]],
    [1, [0, 1, 0, 5], [0, 1, -2, -1]],
    [1, [0, 1, -2, 5]],
    [3, [0, 1, 0, 5], [2, 3, 0, 7], [0, 3, 4, 5], [0, 3, 6, 7]],
    [3, [0, 3, 0, 1], [2, 3, 0, 5], [0, 3, 2, 3], [0, 1, 2, 5], [0, 3, 4, 5]],
    [3, [0, 1, 0, 5], [0, 3, 0, 1], [2, 3, 0, 5]],
  ];
  // The four squares have a fixed darkness: black, red, orange and yellow.
  const squares = [[22.2, 23.4, 1, 2.2, 1], [24, 25.2, 1, 2.2, 0.75], [22.2, 23.4, 3.8, 5, 0.5], [24, 25.2, 3.8, 5, 0.25]];

  // For each cell: 0 is empty, 1 is a letter, more is a square's darkness + 1.
  const [left, top] = [7, 14];
  const shape = new Float32Array(width * height);
  const fill = (x0, x1, y0, y1, value) => {
    for (let y = Math.round(y0 * 5) + top; y < Math.round(y1 * 5) + top; y++) {
      shape.fill(value, y * width + Math.round(x0 * 5) + left, y * width + Math.round(x1 * 5) + left);
    }
  };
  let start = 0;
  for (const [wide, ...boxes] of letters) {
    for (const [x0, x1, y0, y1] of boxes) fill(x0 + start, x1 + start, y0, y1, 1);
    start += wide + 1;
  }
  for (const [x0, x1, y0, y1, dark] of squares) fill(x0, x1, y0, y1, dark + 1);
  const at = (x, y) => (x < 0 || y < 0 || x >= width || y >= height ? 0 : shape[Math.floor(y) * width + Math.floor(x)]);

  const darkness = (x, y, time, slantX, slantY) => {
    const front = at(x, y);
    if (front > 1) return front - 1;
    if (front) {
      const [u, v] = [(x - left) / 5, (y - top) / 5];
      return Math.max(0, Math.min(1, 0.3 + v * 0.045 + (u - 11) * 0.012 + Math.sin(u * 0.5 - time * 0.9) * 0.1));
    }
    // Walk back along the depth until a letter is met. The edge crossed last
    // tells whether an upright side or an underside is seen.
    let before = x;
    for (let step = 1; step <= 16; step++) {
      const [backX, backY] = [x - (slantX * step) / 16, y - (slantY * step) / 16];
      if (at(backX, backY)) return at(before, backY) ? 1 : 0.86;
      before = backX;
    }
    return 0;
  };

  const image = pen.createImageData(width, height);
  const draw = (time) => {
    const slantX = Math.sin(time * 0.45) * 4.75;
    const slantY = 5.25 + Math.cos(time * 0.3) * 1.5;
    for (let y = 0; y < height; y++) {
      for (let x = 0; x < width; x++) {
        const level = darkness(x + 0.5, y + 0.5, time, slantX, slantY) * 4;
        const colour = colours[Math.min(4, Math.floor(level) + (level % 1 > threshold(x, y) ? 1 : 0))];
        image.data.set([...colour, 255], (y * width + x) * 4);
      }
    }
    pen.putImageData(image, 0, 0);
  };

  let time = 9;
  let last = 0;
  let visible = true;
  let moving = !matchMedia("(prefers-reduced-motion: reduce)").matches;
  const label = () => { pause.textContent = moving ? "Pause" : "Play"; };
  const frame = (now) => {
    if (moving && visible && now - last > 60) {
      time += Math.min(0.1, (now - last) / 1000);
      last = now;
      draw(time);
    }
    requestAnimationFrame(frame);
  };
  new IntersectionObserver(([entry]) => { visible = entry.isIntersecting; }).observe(canvas);
  pause.addEventListener("click", () => { moving = !moving; label(); });
  pause.hidden = false;
  label();
  draw(time);
  requestAnimationFrame(frame);
}
