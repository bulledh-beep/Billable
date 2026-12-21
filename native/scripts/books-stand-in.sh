#!/bin/bash
# Puts a stand-in Books add-on into a throwaway Billable data folder, so CI
# can draw the Books screen with a made-up test company. The stand-in only
# says hello and gives canned answers; the real add-on is built elsewhere.
# Usage: scripts/books-stand-in.sh <BILLABLE_USER_DATA>
set -euo pipefail
DATA="$1"
ADDON="$DATA/addons/books"
COMPANY="$DATA/Test Company.tally"
mkdir -p "$ADDON"
: > "$COMPANY"

cat > "$ADDON/tally-books" <<EOF
#!/bin/sh
echo '{"hello":{"name":"tally-books","protocol":1,"version":"0.0.0-stand-in","schema":8}}'
while IFS= read -r line; do
  id=\$(printf '%s' "\$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "\$line" in
    *'"method":"open"'*)
      body='{"name":"Test Company Ltd","path":"$COMPANY","fiscal_year":{"start":"2027-02-01","end":"2028-01-31"},"session_date":"2027-03-31","lock_date":"2027-02-28","accounts":75,"schema":8}' ;;
    *'"method":"trial_balance"'*)
      body='{"as_of":"2027-03-31","rows":[{"number":1060,"name":"Chequing - operating","debit_cents":1225000,"credit_cents":0},{"number":1200,"name":"Accounts receivable","debit_cents":315000,"credit_cents":0},{"number":2310,"name":"GST charged on sales","debit_cents":0,"credit_cents":15000},{"number":3100,"name":"Share capital - common shares","debit_cents":0,"credit_cents":10000},{"number":4100,"name":"Brand partnerships and sponsorships","debit_cents":0,"credit_cents":1800000},{"number":5100,"name":"Contractor fees - staffing","debit_cents":285000,"credit_cents":0}],"total_debit_cents":1825000,"total_credit_cents":1825000,"balanced":true}' ;;
    *) body='{}' ;;
  esac
  printf '{"id":%s,"ok":%s}\n' "\$id" "\$body"
done
EOF
chmod 755 "$ADDON/tally-books"

SHA="$(shasum -a 256 "$ADDON/tally-books" | cut -d' ' -f1)"
SIZE="$(wc -c < "$ADDON/tally-books" | tr -d ' ')"
cat > "$ADDON/addon.json" <<EOF
{"version":"0.0.0-stand-in","protocol":1,"schema":8,"sha256":"$SHA","size":$SIZE,"installed_at":"2026-12-21T00:00:00Z"}
EOF
printf '{"books_company_file":"%s"}\n' "$COMPANY" > "$DATA/ui-prefs.json"
echo "Stand-in Books add-on in $ADDON"
