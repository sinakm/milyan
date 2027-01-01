// The name on the front page: flat black letters made of straight strokes. A
// band of light crosses them, from yellow through orange and red to black,
// drawn by ordered dithering. The grid is 177 by 63 cells, seven to a stroke,
// and the browser enlarges the cells.
{
  const canvas = document.querySelector("#name");
  const pause = document.querySelector("#pause");
  const pen = canvas.getContext("2d");
  const { width, height } = canvas;
  const [black, white] = [[0, 0, 0], [255, 255, 255]];
  const [red, orange, yellow] = [[225, 6, 0], [255, 122, 0], [255, 200, 0]];
  const steps = [white, yellow, orange, red, black];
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
  // The four squares keep their colours: [left, top, colour] in cells.
  const squares = [[156, 22, black], [169, 22, red], [156, 41, orange], [169, 41, yellow]];

  const letter = new Uint8Array(width * height);
  let start = 0;
  for (const [wide, ...boxes] of letters) {
    for (const [x0, x1, y0, y1] of boxes) {
      for (let y = (y0 + 2) * 7; y < (y1 + 2) * 7; y++) letter.fill(1, y * width + (x0 + start) * 7, y * width + (x1 + start) * 7);
    }
    start += wide + 1;
  }

  const image = pen.createImageData(width, height);
  const put = (x, y, colour) => image.data.set([...colour, 255], (y * width + x) * 4);
  for (let y = 0; y < height; y++) for (let x = 0; x < width; x++) put(x, y, white);
  for (const [left, top, colour] of squares) {
    for (let y = top; y < top + 8; y++) for (let x = left; x < left + 8; x++) put(x, y, colour);
  }
  const draw = (time) => {
    const middle = ((time % 8) / 8) * 46 - 10;
    for (let y = 0; y < height; y++) {
      for (let x = 0; x < width; x++) {
        if (!letter[y * width + x]) continue;
        const away = Math.min(1, Math.abs(x / 7 + (y / 7 - 2) * 0.8 - middle) / 5.5);
        const level = (0.22 + 0.78 * away) * 4;
        put(x, y, steps[Math.min(4, Math.floor(level) + (level % 1 > threshold(x, y) ? 1 : 0))]);
      }
    }
    pen.putImageData(image, 0, 0);
  };

  let time = 4;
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
