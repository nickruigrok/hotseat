import { describe, expect, it } from "vite-plus/test";

import { keysymOf } from "../src/keysym.ts";

describe(keysymOf, () => {
  it.each([
    { code: "KeyA", key: "a", keysym: 0x61 },
    { code: "KeyA", key: "A", keysym: 0x41 },
    { code: "Space", key: " ", keysym: 0x20 },
    { code: "Digit1", key: "!", keysym: 0x21 },
    { code: "Semicolon", key: "é", keysym: 0xe9 },
    { code: "KeyE", key: "€", keysym: 0x01_00_20_ac },
    { code: "KeyQ", key: "й", keysym: 0x01_00_04_39 },
    { code: "KeyA", key: "😀", keysym: 0x01_01_f6_00 },
  ])("types the character $key as $keysym", ({ key, code, keysym }) => {
    expect(keysymOf({ code, key })).toBe(keysym);
  });

  it.each([
    { code: "Enter", key: "Enter", keysym: 0xff_0d },
    { code: "NumpadEnter", key: "Enter", keysym: 0xff_0d },
    { code: "Tab", key: "Tab", keysym: 0xff_09 },
    { code: "Backspace", key: "Backspace", keysym: 0xff_08 },
    { code: "Escape", key: "Escape", keysym: 0xff_1b },
    { code: "Delete", key: "Delete", keysym: 0xff_ff },
    { code: "Insert", key: "Insert", keysym: 0xff_63 },
    { code: "Home", key: "Home", keysym: 0xff_50 },
    { code: "End", key: "End", keysym: 0xff_57 },
    { code: "PageUp", key: "PageUp", keysym: 0xff_55 },
    { code: "PageDown", key: "PageDown", keysym: 0xff_56 },
    { code: "ArrowLeft", key: "ArrowLeft", keysym: 0xff_51 },
    { code: "ArrowUp", key: "ArrowUp", keysym: 0xff_52 },
    { code: "ArrowRight", key: "ArrowRight", keysym: 0xff_53 },
    { code: "ArrowDown", key: "ArrowDown", keysym: 0xff_54 },
    { code: "F1", key: "F1", keysym: 0xff_be },
    { code: "F10", key: "F10", keysym: 0xff_c7 },
    { code: "F12", key: "F12", keysym: 0xff_c9 },
    { code: "AltRight", key: "AltGraph", keysym: 0xfe_03 },
  ])("maps $key to $keysym", ({ key, code, keysym }) => {
    expect(keysymOf({ code, key })).toBe(keysym);
  });

  it.each([
    { code: "ShiftLeft", key: "Shift", keysym: 0xff_e1 },
    { code: "ShiftRight", key: "Shift", keysym: 0xff_e2 },
    { code: "ControlLeft", key: "Control", keysym: 0xff_e3 },
    { code: "ControlRight", key: "Control", keysym: 0xff_e4 },
    { code: "AltLeft", key: "Alt", keysym: 0xff_e9 },
    { code: "AltRight", key: "Alt", keysym: 0xff_ea },
    { code: "MetaLeft", key: "Meta", keysym: 0xff_eb },
    { code: "MetaRight", key: "Meta", keysym: 0xff_ec },
  ])("tells $code from its twin", ({ key, code, keysym }) => {
    expect(keysymOf({ code, key })).toBe(keysym);
  });

  it.each([
    "Dead",
    "Process",
    "Unidentified",
    "F13",
    "MediaPlayPause",
    "é",
    "\u007F",
    "\u0085",
    "\u009F",
    "constructor",
    "toString",
  ])("has no keysym for %s", (key) => {
    expect(keysymOf({ code: "", key })).toBeNull();
  });
});
