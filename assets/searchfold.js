/* Search folding: both sides of every Pico search
   pass through here, so spelling variants of one word match.
   Persian and Arabic share a script but not every code point
   (yeh and kaf each have two), a zero-width non-joiner sits
   inside words, vowel marks come and go, and digits have
   three sets; Latin accents fold too. Stored text is never
   rewritten — only the comparison copy changes. */
function searchFold(value) {
  return String(value || "")
    .normalize("NFD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase()
    .replace(/[\u064a\u0649]/g, "\u06cc")
    .replace(/\u0643/g, "\u06a9")
    .replace(/[\u0622\u0623\u0625\u0671]/g, "\u0627")
    .replace(/\u0629/g, "\u0647")
    .replace(/[\u0640\u064b-\u065f\u0670\u06d6-\u06dc\u06df-\u06e4\u06e7\u06e8\u06ea-\u06ed]/g, "")
    .replace(/[\u200c\u200d\u200e\u200f\u061c\ufeff]/g, "")
    .replace(/[\u0660-\u0669]/g, function (d) { return String(d.charCodeAt(0) - 0x660); })
    .replace(/[\u06f0-\u06f9]/g, function (d) { return String(d.charCodeAt(0) - 0x6f0); });
}
