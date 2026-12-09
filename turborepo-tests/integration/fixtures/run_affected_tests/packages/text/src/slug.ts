export function slugify(text: string): string {
  return text.toLowerCase().trim().split(" ").join("-");
}
