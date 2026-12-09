/**
 * XKB keysyms (xkbcommon's `xkbcommon-keysyms.h`) for DOM keyboard events.
 *
 * A key with left and right variants is told apart by `event.code`; the
 * logo key is `Super`, as XKB maps it on Linux.
 */
const NAMED_KEYSYMS: ReadonlyMap<string, number> = new Map([
  ["AltGraph", 0xfe_03],
  ["ArrowDown", 0xff_54],
  ["ArrowLeft", 0xff_51],
  ["ArrowRight", 0xff_53],
  ["ArrowUp", 0xff_52],
  ["Backspace", 0xff_08],
  ["CapsLock", 0xff_e5],
  ["Delete", 0xff_ff],
  ["End", 0xff_57],
  ["Enter", 0xff_0d],
  ["Escape", 0xff_1b],
  ["Home", 0xff_50],
  ["Insert", 0xff_63],
  ["PageDown", 0xff_56],
  ["PageUp", 0xff_55],
  ["Tab", 0xff_09],
]);

/** Left and right keysyms of each modifier; the right one follows the left. */
const MODIFIER_KEYSYMS: ReadonlyMap<string, number> = new Map([
  ["Alt", 0xff_e9],
  ["Control", 0xff_e3],
  ["Meta", 0xff_eb],
  ["Shift", 0xff_e1],
]);

const F1 = 0xff_be;
const FUNCTION_KEY = /^F(?<number>[1-9]|1[0-2])$/u;

/** Keysyms equal Latin-1 code points; other characters are offset. */
const UNICODE_KEYSYM_OFFSET = 0x01_00_00_00;
const isLatin1Printable = (codePoint: number): boolean =>
  (codePoint >= 0x20 && codePoint <= 0x7e) ||
  (codePoint >= 0xa0 && codePoint <= 0xff);
/** C0 and C1 control characters, and DEL: nothing to type. */
const isControl = (codePoint: number): boolean =>
  codePoint < 0x20 || (codePoint >= 0x7f && codePoint <= 0x9f);

/**
 * The keysym of a key, or `null` for keys a Seat can't type: dead keys,
 * composition, and keys outside this table.
 */
export const keysymOf = ({
  key,
  code,
}: Pick<KeyboardEvent, "key" | "code">): number | null => {
  const named = NAMED_KEYSYMS.get(key);
  if (named !== undefined) {
    return named;
  }
  const modifier = MODIFIER_KEYSYMS.get(key);
  if (modifier !== undefined) {
    return code.endsWith("Right") ? modifier + 1 : modifier;
  }
  const functionKey = FUNCTION_KEY.exec(key)?.groups?.number;
  if (functionKey !== undefined) {
    return F1 + Number(functionKey) - 1;
  }
  const [character, ...rest] = key;
  const codePoint = character?.codePointAt(0);
  if (codePoint === undefined || rest.length > 0 || isControl(codePoint)) {
    return null;
  }
  return isLatin1Printable(codePoint)
    ? codePoint
    : UNICODE_KEYSYM_OFFSET + codePoint;
};
