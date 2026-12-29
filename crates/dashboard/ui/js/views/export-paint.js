// Drawing shared by the Calendar export and the year in review.
import { albumKey, artistPhotoKey, highlightKey } from "./highlights.js";

export const ink = "#f4f5f7";
export const muted = "#c0c4cd";
export const amber = "#f5a623";

// A thin amber line that fades out, like the dividers in the app.
export function rule(ctx, x, y, width) {
  const line = ctx.createLinearGradient(x, 0, x + width, 0);
  line.addColorStop(0, "rgba(255, 181, 71, 0.5)");
  line.addColorStop(0.55, "rgba(217, 119, 6, 0.3)");
  line.addColorStop(1, "rgba(225, 75, 66, 0.12)");
  ctx.fillStyle = line;
  ctx.fillRect(x, y, width, 1);
}

export function coverFor(covers, custom, id, item, inRanking = false) {
  if (id === "artist" && inRanking) {
    // The image the user chose, the photo, or an album of theirs.
    return custom.get(artistPhotoKey(item)) || covers.get(artistPhotoKey(item)) || (item.cover && albumCover(covers, custom, item.cover));
  }
  const key = highlightKey(id, item);
  const keys = [key];
  if (id === "song" && item.cover) keys.push(albumKey(item.cover));
  if (id === "artist") keys.push(artistPhotoKey(item));
  // The user's own cover beats a picked release, which beats a local cover, which beats an online one.
  for (const tier of [custom, covers.picked, covers.local, covers.online]) {
    for (const candidate of keys) {
      const found = tier.get(candidate);
      if (found) return found;
    }
  }
}

export function albumCover(covers, custom, album) {
  const key = albumKey(album);
  return custom.get(key) || covers.get(key);
}

export function artworkTile(ctx, image, label, x, y, tileWidth, tileHeight = tileWidth) {
  if (!image) {
    ctx.fillStyle = "#17171a";
    ctx.fillRect(x, y, tileWidth, tileHeight);
  }
  if (image) {
    const scale = Math.min(tileWidth / image.naturalWidth, tileHeight / image.naturalHeight);
    const w = image.naturalWidth * scale;
    const h = image.naturalHeight * scale;
    ctx.drawImage(image, x + (tileWidth - w) / 2, y + (tileHeight - h) / 2, w, h);
  } else {
    ctx.font = "600 17px Inter, Segoe UI, sans-serif";
    ctx.fillStyle = muted;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillText(label, x + tileWidth / 2, y + tileHeight / 2);
  }
}

// "2LogIt" in the style of the app icon, drawn in every export.
export const logo = new Image();
logo.src = "wordmark.svg";
export const logoReady = logo.decode().catch(() => {});

export function text(ctx, value, x, y, size, color, bold = false, max = Infinity) {
  ctx.font = (bold ? "700 " : "600 ") + size + "px Inter, Segoe UI, sans-serif";
  ctx.fillStyle = color;
  ctx.textAlign = "left";
  ctx.textBaseline = "top";
  const characters = Array.from(value);
  if (ctx.measureText(value).width > max) {
    while (characters.length && ctx.measureText(characters.join("") + "…").width > max) characters.pop();
    value = characters.join("") + "…";
  }
  ctx.fillText(value, x, y);
}

// The colours of the activity levels, from the app's theme.
export function heatColors(element) {
  const theme = getComputedStyle(element);
  return [0, 1, 2, 3, 4].map((level) => theme.getPropertyValue(`--heat-${level}`).trim());
}
