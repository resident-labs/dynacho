export type OfficeKind = "word" | "spreadsheet" | "slides";
export type ThemeMode = "dark" | "light";

export type OfficeTheme = {
  mode: ThemeMode;
  bg: string;
  sidebar: string;
  raised: string;
  line: string;
  firm: string;
  selected: string;
  hover: string;
  focus: string;
  text: string;
  muted: string;
  shadow: string;
};

export const DEFAULT_DARK_THEME: OfficeTheme = {
  mode: "dark",
  bg: "#131416",
  sidebar: "#0c0d0e",
  raised: "#1b1c1f",
  line: "rgb(255 255 255 / 8%)",
  firm: "rgb(255 255 255 / 14%)",
  selected: "rgb(255 255 255 / 9%)",
  hover: "rgb(255 255 255 / 4%)",
  focus: "#93a6f5",
  text: "#e8e9eb",
  muted: "#9c9fa6",
  shadow: "rgb(0 0 0 / 36%)",
};

export type OfficeParentMessage =
  | { type: "office:render"; id: number; kind: OfficeKind; name: string; buffer: ArrayBuffer; theme: OfficeTheme }
  | { type: "office:theme"; theme: OfficeTheme };

export type OfficeFrameMessage =
  | { type: "office:ready" }
  | { type: "office:rendered"; id: number }
  | { type: "office:error"; id: number }
  | { type: "office:open"; url: string }
  | { type: "office:close" };

export const validHttpUrl = (value: unknown): string | null => {
  if (typeof value !== "string" || value.length === 0 || value.length > 4096) return null;
  let parsed: URL;
  try {
    parsed = new URL(value);
  } catch {
    return null;
  }
  return parsed.protocol === "http:" || parsed.protocol === "https:" ? parsed.href : null;
};

function inferOfficeKind(name: string, mime?: unknown): OfficeKind | null {
  const lower = name.toLowerCase();
  if (lower.endsWith(".docx")) return "word";
  if (lower.endsWith(".xlsx")) return "spreadsheet";
  if (lower.endsWith(".pptx")) return "slides";
  if (typeof mime === "string") {
    const m = mime.toLowerCase();
    if (m.includes("wordprocessingml")) return "word";
    if (m.includes("spreadsheetml")) return "spreadsheet";
    if (m.includes("presentationml")) return "slides";
  }
  return null;
}

export function parseOfficeParentMessage(data: unknown): OfficeParentMessage | null {
  if (!data || typeof data !== "object") return null;
  const record = data as Record<string, unknown>;
  if (record.type === "office:theme") {
    const theme = parseTheme(record.theme);
    return theme ? { type: "office:theme", theme } : null;
  }
  if (
    record.type === "office:render" &&
    typeof record.id === "number" &&
    Number.isInteger(record.id) &&
    typeof record.name === "string" &&
    record.buffer instanceof ArrayBuffer
  ) {
    const kind =
      record.kind === "word" || record.kind === "spreadsheet" || record.kind === "slides"
        ? record.kind
        : inferOfficeKind(record.name, record.mimeType ?? record.mime_type);
    if (!kind) return null;
    const theme = record.theme === undefined ? DEFAULT_DARK_THEME : parseTheme(record.theme);
    if (!theme) return null;
    return {
      type: "office:render",
      id: record.id,
      kind,
      name: record.name,
      buffer: record.buffer,
      theme,
    };
  }
  return null;
}

const themeKeys: readonly (keyof Omit<OfficeTheme, "mode">)[] = [
  "bg",
  "sidebar",
  "raised",
  "line",
  "firm",
  "selected",
  "hover",
  "focus",
  "text",
  "muted",
  "shadow",
];

function parseTheme(value: unknown): OfficeTheme | null {
  if (!value || typeof value !== "object") return null;
  const record = value as Record<string, unknown>;
  if (record.mode !== "dark" && record.mode !== "light") return null;
  const out = { mode: record.mode } as OfficeTheme;
  for (const key of themeKeys) {
    const item = record[key];
    if (typeof item !== "string" || item.length === 0 || item.length > 64) return null;
    out[key] = item;
  }
  return out;
}
