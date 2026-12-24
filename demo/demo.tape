# Re-record from the repo root:  vhs demo/demo.tape
Output demo/demo.gif

Set Shell "bash"
Set FontSize 16
Set Width 1200
Set Height 640
Set Padding 12
Set Theme "Catppuccin Mocha"
Set Framerate 12
Set TypingSpeed 55ms

Hide
Type "export PATH=$PWD/target/release:$PATH XDG_CONFIG_HOME=$PWD/demo/config XDG_DATA_HOME=$(mktemp -d)" Enter
Type "rm -f demo/config/querywise/history.json; python3 -I demo/make_demo_db.py && clear" Enter
Type "querywise -f demo/demo.db" Enter
Sleep 2s
Show

# 1. Browse the schema
Sleep 2s
# (Tab cycles Chat -> SQL -> Results -> Schema)
Tab
Tab
Tab
Sleep 800ms
Down
Sleep 3s

# 2. A SELECT with a join; email and ssn are masked by the config
Tab
Type "SELECT u.name, u.email, u.ssn, o.item, o.total FROM users u JOIN orders o ON o.user_id = u.id" Enter
Sleep 5s

# 3. Safe mode refuses a DELETE
Type "DELETE FROM orders WHERE total > 50" Enter
Sleep 5s

Hide
Ctrl+Q
Sleep 500ms
Type "rm -f demo/config/querywise/history.json" Enter
Sleep 500ms
