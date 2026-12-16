import json, sys
from freefall.brain import prompt as p
from freefall.decide import base as db
def rs(s):
    # Rust string literal via JSON escaping (compatible for \n \" \\ \uXXXX -> need \u{..})
    out = []
    for ch in s:
        o = ord(ch)
        if ch == '\\': out.append('\\\\')
        elif ch == '"': out.append('\\"')
        elif ch == '\n': out.append('\\n')
        elif ch == '\r': out.append('\\r')
        elif ch == '\t': out.append('\\t')
        elif o < 0x20: out.append('\\u{%x}' % o)
        else: out.append(ch)
    return '"' + ''.join(out) + '"'
names = {
 "PROMPT_MACOS": p._PROMPTS["macos"], "PROMPT_WINDOWS": p._PROMPTS["windows"], "PROMPT_LINUX": p._PROMPTS["linux"],
 "MAC_SPOTLIGHT_LINE": p._MAC_SPOTLIGHT_LINE, "MAC_OPEN_LINES": p._MAC_OPEN_LINES,
 "OPEN_COMMAND_LINE": p.OPEN_COMMAND_LINE, "BACKGROUND_HINT": p.BACKGROUND_HINT, "GRID_NOTE": p.GRID_NOTE,
 "POINT_PROMPT": p.POINT_PROMPT, "ELEMENT_PROMPT": p.ELEMENT_PROMPT, "GUIDE_PROMPT": p.GUIDE_PROMPT,
 "GUIDE_PROMPT_V1": p.GUIDE_PROMPT_V1, "GUIDE_ELEMENT_PROMPT": p.GUIDE_ELEMENT_PROMPT,
 "DRAW_ELEMENT_PROMPT": p.DRAW_ELEMENT_PROMPT, "DRAW_VISIBLE_NOTE": p.DRAW_VISIBLE_NOTE,
 "DRAW_SECTION": p.DRAW_SECTION, "LANGUAGE_PROMPT": p.LANGUAGE_PROMPT,
}
print("// Generated from freefall.brain.prompt (upstream MIT) by tools/gen_prompt.py. Do not edit.")
for k, v in names.items():
    print(f"pub const {k}: &str = {rs(v)};")
# decide questions
import inspect
for fn in ["addressed_to_agent","target","step_done","risk","needs_replan"]:
    f = getattr(db, fn, None)
    if f is None: continue
    try: q = f()
    except TypeError: continue
    print(f"pub const Q_{fn.upper()}_INSTRUCTIONS: &str = {rs(q.instructions)};")
    print(f"// {fn}: kind={q.kind} options={q.options} levels={q.levels}")
