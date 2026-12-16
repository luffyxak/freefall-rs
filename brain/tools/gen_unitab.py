import unicodedata, sys
KNOWN = ("LATIN", "CYRILLIC", "ARABIC", "DEVANAGARI", "CJK", "HIRAGANA", "KATAKANA", "HANGUL")
def ranges(pred):
    out=[]; start=None; prev=None; val=None
    for cp in range(0x110000):
        v = pred(chr(cp))
        if v is not None and v is not False:
            if start is not None and v == val and cp == prev+1:
                prev = cp; continue
            if start is not None: out.append((start, prev, val))
            start, prev, val = cp, cp, v
        else:
            if start is not None: out.append((start, prev, val)); start=None
    if start is not None: out.append((start, prev, val))
    return out
def alpha(ch):
    if not ch.isalpha(): return None
    name = unicodedata.name(ch, "")
    for i, s in enumerate(KNOWN):
        if name.startswith(s): return i
    return 255
print(f"// Generated from Python {sys.version.split()[0]} unicodedata {unicodedata.unidata_version} by tools/gen_unitab.py. Do not edit.")
a = ranges(alpha)
print("/// (lo, hi, script): str.isalpha() code points; script indexes KNOWN_SCRIPTS, 255 = another script.")
print("pub const ALPHA: &[(u32, u32, u8)] = &[" + ",".join(f"(0x{l:x},0x{h:x},{v})" for l,h,v in a) + "];")
for name, cats in [("ND", ("Nd",)), ("MN", ("Mn",)), ("CC_CF", ("Cc","Cf")), ("CC", ("Cc",))]:
    r = ranges(lambda ch: True if unicodedata.category(ch) in cats else None)
    print(f"pub const {name}: &[(u32, u32)] = &[" + ",".join(f"(0x{l:x},0x{h:x})" for l,h,_ in r) + "];")
print('pub const KNOWN_SCRIPTS: &[&str] = &[' + ", ".join(f'"{s}"' for s in KNOWN) + "];")
print(f'pub const UNIDATA: &str = "{unicodedata.unidata_version}";')
