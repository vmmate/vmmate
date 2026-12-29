import sys, json
print('COMPATV1', sys.version_info[:2], json.dumps({'ok': 1 + 1}))
