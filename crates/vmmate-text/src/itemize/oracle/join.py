import sys
cases = open(sys.argv[1]).read().splitlines()
outs = open(sys.argv[2]).read().splitlines()
assert len(cases) == len(outs)
with open(sys.argv[3], "w") as f:
    for c, o in zip(cases, outs):
        f.write(f"{c} => {o}\n")
