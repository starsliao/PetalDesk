import { clsx, type ClassValue } from "clsx";
import { extendTailwindMerge } from "tailwind-merge";

const twMerge = extendTailwindMerge({
  extend: {
    theme: {
      text: [
        "badge",
        "caption",
        "body",
        "strong",
        "section",
        "title",
        "page",
        "metric",
      ],
      radius: ["control", "panel", "dialog"],
      shadow: ["v7-sm", "v7-md", "v7-lg"],
      spacing: ["control", "control-sm", "nav-row", "card-y"],
    },
    classGroups: {
      "min-h": [{ "min-h": ["card"] }],
    },
  },
});

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs));
}
