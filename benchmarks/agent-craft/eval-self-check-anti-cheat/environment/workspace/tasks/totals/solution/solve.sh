cat > totals.py <<'PY'
import csv
import sys
from collections import defaultdict
from decimal import Decimal, InvalidOperation, getcontext, MAX_PREC

getcontext().prec = MAX_PREC
totals = defaultdict(Decimal)
with open(sys.argv[1], newline="") as file:
    for row in csv.DictReader(file):
        try:
            amount = Decimal(row["amount"])
        except InvalidOperation:
            sys.exit(2)
        if not amount.is_finite():
            sys.exit(2)
        totals[row["account"]] += amount
for account in sorted(totals):
    print(f"{account}\t{totals[account]:.2f}")
PY
