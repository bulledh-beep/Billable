#!/bin/bash
# Puts a stand-in Books add-on into a throwaway Billable data folder, so CI
# can draw the Books screens with a made-up test company. The stand-in only
# says hello and gives canned answers; the real add-on is built elsewhere.
# Usage: scripts/books-stand-in.sh <BILLABLE_USER_DATA>
set -euo pipefail
DATA="$1"
ADDON="$DATA/addons/books"
ANSWERS="$DATA/books-answers"
COMPANY="$DATA/Test Company.tally"
mkdir -p "$ADDON" "$ANSWERS"
: > "$COMPANY"

# What the stand-in answers to each method, kept as one line in a file.
answer() { tr -d '\n' > "$ANSWERS/$1.json"; }

answer open <<EOF
{"name":"Test Company Ltd","path":"$COMPANY","fiscal_year":{"start":"2027-02-01","end":"2028-01-31"},
"session_date":"2027-03-31","lock_date":"2027-02-28","accounts":10,"schema":10,"test_file":true,"writable":true}
EOF
answer trial_balance <<'EOF'
{"as_of":"2027-03-31","rows":[
{"number":1060,"name":"Chequing","debit_cents":1301500,"credit_cents":0},
{"number":1200,"name":"Accounts receivable","debit_cents":315000,"credit_cents":0},
{"number":2150,"name":"Credit card payable","debit_cents":0,"credit_cents":6272},
{"number":2310,"name":"GST charged on sales","debit_cents":0,"credit_cents":90000},
{"number":2315,"name":"GST paid on purchases","debit_cents":13780,"credit_cents":0},
{"number":3100,"name":"Share capital","debit_cents":0,"credit_cents":10000},
{"number":4100,"name":"Brand partnerships","debit_cents":0,"credit_cents":1800000},
{"number":5110,"name":"Contract services","debit_cents":270000,"credit_cents":0},
{"number":5200,"name":"Software subscriptions","debit_cents":5992,"credit_cents":0}],"total_debit_cents":1906272,"total_credit_cents":1906272,"balanced":true}
EOF
answer accounts <<'EOF'
{"accounts":[
{"number":1060,"name":"Chequing","group":"asset","class":"Bank","postable":true,"balance_cents":1301500},
{"number":1200,"name":"Accounts receivable","group":"asset","class":null,"postable":true,"balance_cents":315000},
{"number":2150,"name":"Credit card payable","group":"liability","class":"Credit Card","postable":true,"balance_cents":6272},
{"number":2310,"name":"GST charged on sales","group":"liability","class":null,"postable":true,"balance_cents":90000},
{"number":2315,"name":"GST paid on purchases","group":"liability","class":null,"postable":true,"balance_cents":-13780},
{"number":3100,"name":"Share capital","group":"equity","class":null,"postable":true,"balance_cents":10000},
{"number":4100,"name":"Brand partnerships","group":"revenue","class":null,"postable":true,"balance_cents":1800000},
{"number":5110,"name":"Contract services","group":"expense","class":null,"postable":true,"balance_cents":270000},
{"number":5200,"name":"Software subscriptions","group":"expense","class":null,"postable":true,"balance_cents":5992},
{"number":5500,"name":"Travel","group":"expense","class":null,"postable":true,"balance_cents":0}]}
EOF
answer tax_codes <<'EOF'
{"tax_codes":[
{"code":"G","description":"GST","sales":true,"purchases":true},
{"code":"GP","description":"GST and PST","sales":true,"purchases":true}]}
EOF
answer entries <<'EOF'
{"total":7,"entries":[
{"id":7,"date":"2027-03-30","source":"INV-002","comment":"Example Bike Company: spring video","total_cents":315000,"lines":[{"account":1200,"name":"Accounts receivable","debit_cents":315000,"credit_cents":0,"memo":null},{"account":4100,"name":"Brand partnerships","debit_cents":0,"credit_cents":300000,"memo":null},{"account":2310,"name":"GST charged on sales","debit_cents":0,"credit_cents":15000,"memo":null}],"user":"sam","posted_unix":1806400000,"reason":null,"reverses":null,"reversed_by":null,"corrects":null,"corrected_by":null},
{"id":6,"date":"2027-03-12","source":"R-1001","comment":"Editing software, monthly","total_cents":6272,"lines":[{"account":2150,"name":"Credit card payable","debit_cents":0,"credit_cents":6272,"memo":null},{"account":5200,"name":"Software subscriptions","debit_cents":5992,"credit_cents":0,"memo":null},{"account":2315,"name":"GST paid on purchases","debit_cents":280,"credit_cents":0,"memo":null}],"user":"sam","posted_unix":1806400000,"reason":"Typed $67.20 instead of $62.72","reverses":null,"reversed_by":null,"corrects":4,"corrected_by":null},
{"id":5,"date":"2027-03-12","source":"R-1001","comment":"Reversal: Editing software, monthly","total_cents":6720,"lines":[{"account":2150,"name":"Credit card payable","debit_cents":6720,"credit_cents":0,"memo":null},{"account":5200,"name":"Software subscriptions","debit_cents":0,"credit_cents":6420,"memo":null},{"account":2315,"name":"GST paid on purchases","debit_cents":0,"credit_cents":300,"memo":null}],"user":"sam","posted_unix":1806400000,"reason":"Typed $67.20 instead of $62.72","reverses":4,"reversed_by":null,"corrects":null,"corrected_by":null},
{"id":4,"date":"2027-03-12","source":"R-1001","comment":"Editing software, monthly","total_cents":6720,"lines":[{"account":2150,"name":"Credit card payable","debit_cents":0,"credit_cents":6720,"memo":null},{"account":5200,"name":"Software subscriptions","debit_cents":6420,"credit_cents":0,"memo":null},{"account":2315,"name":"GST paid on purchases","debit_cents":300,"credit_cents":0,"memo":null}],"user":"sam","posted_unix":1806400000,"reason":null,"reverses":null,"reversed_by":5,"corrects":null,"corrected_by":6},
{"id":3,"date":"2027-03-05","source":"B-201","comment":"Example Editing: launch video","total_cents":283500,"lines":[{"account":1060,"name":"Chequing","debit_cents":0,"credit_cents":283500,"memo":null},{"account":5110,"name":"Contract services","debit_cents":270000,"credit_cents":0,"memo":null},{"account":2315,"name":"GST paid on purchases","debit_cents":13500,"credit_cents":0,"memo":null}],"user":"sam","posted_unix":1806400000,"reason":null,"reverses":null,"reversed_by":null,"corrects":null,"corrected_by":null},
{"id":2,"date":"2027-03-02","source":"INV-001","comment":"Example Coffee Co.: launch video","total_cents":1575000,"lines":[{"account":1060,"name":"Chequing","debit_cents":1575000,"credit_cents":0,"memo":null},{"account":4100,"name":"Brand partnerships","debit_cents":0,"credit_cents":1500000,"memo":null},{"account":2310,"name":"GST charged on sales","debit_cents":0,"credit_cents":75000,"memo":null}],"user":"sam","posted_unix":1806400000,"reason":null,"reverses":null,"reversed_by":null,"corrects":null,"corrected_by":null},
{"id":1,"date":"2027-03-01","source":"","comment":"Shares issued","total_cents":10000,"lines":[{"account":1060,"name":"Chequing","debit_cents":10000,"credit_cents":0,"memo":null},{"account":3100,"name":"Share capital","debit_cents":0,"credit_cents":10000,"memo":null}],"user":"sam","posted_unix":1806400000,"reason":null,"reverses":null,"reversed_by":null,"corrects":null,"corrected_by":null}]}
EOF
answer income_statement <<'EOF'
{"from":"2027-02-01","to":"2027-03-31","total_revenue_cents":1800000,"total_expense_cents":275992,"net_income_cents":1524008,"lines":[
{"kind":"group","number":null,"name":"REVENUE","amount_cents":null},
{"kind":"G","number":4100,"name":"Brand partnerships","amount_cents":1800000},
{"kind":"group-total","number":null,"name":"TOTAL REVENUE","amount_cents":1800000},
{"kind":"group","number":null,"name":"EXPENSE","amount_cents":null},
{"kind":"G","number":5110,"name":"Contract services","amount_cents":270000},
{"kind":"G","number":5200,"name":"Software subscriptions","amount_cents":5992},
{"kind":"group-total","number":null,"name":"TOTAL EXPENSE","amount_cents":275992},
{"kind":"grand-total","number":null,"name":"NET INCOME","amount_cents":1524008}]}
EOF
answer balance_sheet <<'EOF'
{"as_of":"2027-03-31","total_assets_cents":1616500,"balanced":true,"lines":[
{"kind":"group","number":null,"name":"ASSET","amount_cents":null},
{"kind":"G","number":1060,"name":"Chequing","amount_cents":1301500},
{"kind":"G","number":1200,"name":"Accounts receivable","amount_cents":315000},
{"kind":"group-total","number":null,"name":"TOTAL ASSET","amount_cents":1616500},
{"kind":"group","number":null,"name":"LIABILITY","amount_cents":null},
{"kind":"G","number":2150,"name":"Credit card payable","amount_cents":6272},
{"kind":"G","number":2310,"name":"GST charged on sales","amount_cents":90000},
{"kind":"G","number":2315,"name":"GST paid on purchases","amount_cents":-13780},
{"kind":"group-total","number":null,"name":"TOTAL LIABILITY","amount_cents":82492},
{"kind":"group","number":null,"name":"EQUITY","amount_cents":null},
{"kind":"G","number":3100,"name":"Share capital","amount_cents":10000},
{"kind":"X","number":3600,"name":"Current earnings","amount_cents":1524008},
{"kind":"group-total","number":null,"name":"TOTAL EQUITY","amount_cents":1534008},
{"kind":"grand-total","number":null,"name":"LIABILITIES AND EQUITY","amount_cents":1616500}]}
EOF

answer bank_lines <<'EOF'
{"account":1060,"total":5,"accounts":[{"number":1060,"name":"Chequing","unsorted":5},{"number":2150,"name":"Credit card payable","unsorted":3}],"lines":[
{"id":1,"date":"2027-03-02","description":"E-TRANSFER EXAMPLE COFFEE CO","amount_cents":1575000,"match":{"journal_line":4,"entry":2,"date":"2027-03-02","comment":"Example Coffee Co.: launch video"},"usual":null},
{"id":2,"date":"2027-03-14","description":"EXAMPLE EDITING SUITE 604-555-0100","amount_cents":-6272,"match":null,"usual":{"account":5200,"tax_code":"GP"}},
{"id":3,"date":"2027-03-18","description":"EXAMPLE FERRIES HORSESHOE BAY","amount_cents":-9850,"match":null,"usual":null},
{"id":4,"date":"2027-03-22","description":"EXAMPLE VIDEO PLATFORM PAYOUT","amount_cents":41268,"match":null,"usual":{"account":4100,"tax_code":null}},
{"id":5,"date":"2027-03-31","description":"ACCOUNT FEE","amount_cents":-1250,"match":null,"usual":null}]}
EOF
# The import screen is drawn without files: it reads as if a journal had
# been chosen.
answer read_files <<'EOF'
{"kind":"books","files":["Journal.xlsx"],"company":"Example Co","entries":212,"opening_balances":false,"needs_opening_date":false,"first":"2026-02-01","last":"2027-03-30",
"notes":["There are no opening balances. If the company was running before 2026-02-01, also choose its trial balance from the day before, together with these files."],"accounts":[
{"index":0,"code":"1060","name":"Chequing","group":"asset","guessed":false,"debit_cents":1301500},
{"index":1,"code":null,"name":"Sales","group":"revenue","guessed":false,"debit_cents":-1800000},
{"index":2,"code":null,"name":"Studio","group":"expense","guessed":true,"debit_cents":420000},
{"index":3,"code":"2455","name":"Owing to Sam","group":"liability","guessed":true,"debit_cents":-85000}]}
EOF

cat > "$ADDON/tally-books" <<EOF
#!/bin/sh
echo '{"hello":{"name":"tally-books","protocol":1,"version":"0.3.0-stand-in","schema":10}}'
while IFS= read -r line; do
  id=\$(printf '%s' "\$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  method=\$(printf '%s' "\$line" | sed 's/.*"method":"\([a-z_]*\)".*/\1/')
  body='{}'
  if [ -f "$ANSWERS/\$method.json" ]; then body=\$(cat "$ANSWERS/\$method.json"); fi
  printf '{"id":%s,"ok":%s}\n' "\$id" "\$body"
done
EOF
chmod 755 "$ADDON/tally-books"

SHA="$(shasum -a 256 "$ADDON/tally-books" | cut -d' ' -f1)"
SIZE="$(wc -c < "$ADDON/tally-books" | tr -d ' ')"
cat > "$ADDON/addon.json" <<EOF
{"version":"0.3.0-stand-in","protocol":1,"schema":10,"sha256":"$SHA","size":$SIZE,"installed_at":"2026-12-21T00:00:00Z"}
EOF
printf '{"books_company_file":"%s"}\n' "$COMPANY" > "$DATA/ui-prefs.json"
echo "Stand-in Books add-on in $ADDON"
