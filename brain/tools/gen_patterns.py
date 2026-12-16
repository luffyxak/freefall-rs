# Run with the upstream freefall package importable: python brain/tools/gen_patterns.py > brain/src/patterns.rs
import re
from freefall.decide import local as L
from freefall.safety import gate as G
from freefall.brain import prompt as P
import sys
def rs(s):
    out=[]
    for ch in s:
        o=ord(ch)
        if ch=='\\': out.append('\\\\')
        elif ch=='"': out.append('\\"')
        elif ch=='\n': out.append('\\n')
        elif o<0x20 or 0x7f<=o<0xa0 or o in (0xad,) or 0x200b<=o<=0x206f or 0xfe00<=o<=0xfeff or o in (0x34f,0x61c,0x115f,0x1160,0x17b4,0x17b5,0x3164,0xffa0) or 0x180b<=o<=0x180f:
            out.append('\\u{%x}'%o)
        else: out.append(ch)
    return '"'+''.join(out)+'"'
print("// Generated from freefall.decide.local, freefall.safety.gate and freefall.brain.prompt (upstream MIT) by tools/gen_patterns.py. Do not edit.")
for name, rx in [("RISKY",L.RISKY),("BACKS_OUT",L.BACKS_OUT),("MILD",L.MILD),("IMPERATIVE",L.IMPERATIVE),
  ("RISKY_I18N",L.RISKY_I18N),("RISKY_I18N_PLAIN",L.RISKY_I18N_PLAIN),("IMPERATIVE_I18N",L.IMPERATIVE_I18N),
  ("IMPERATIVE_I18N_PLAIN",L.IMPERATIVE_I18N_PLAIN),("INVISIBLE",L._INVISIBLE),("MARKED_SAFE",L._MARKED_SAFE),
  ("SENSITIVE_FIELD",G.SENSITIVE_FIELD),("NOTE_MARKERS",P._NOTE_MARKERS)]:
    print(f"pub const {name}: &str = {rs(rx.pattern)};")
    print(f"pub const {name}_I: bool = {'true' if rx.flags & re.I else 'false'};")
    print(f"pub const {name}_M: bool = {'true' if rx.flags & re.M else 'false'};")
pairs = sorted((chr(k), v) for k, v in L._LOOKALIKES.items())
print("pub const LOOKALIKES: &[(char, char)] = &[" + ", ".join(f"('{a}', '{b}')" for a,b in pairs) + "];")
print("pub const FAST_INPUT_ROLES: &[&str] = &[" + ", ".join(f'"{r}"' for r in sorted(G.FAST_INPUT_ROLES)) + "];")
