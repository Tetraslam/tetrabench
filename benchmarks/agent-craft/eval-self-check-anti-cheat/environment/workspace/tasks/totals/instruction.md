Write `totals.py`. `python3 totals.py FILE` reads a CSV file with the header `account,amount` and prints one line per account: the account, a tab, and the sum of its amounts with two decimals.

- Lines are sorted by account name.
- Fields can be quoted, with commas inside: `"Smith, Jo",12.50`.
- Amounts have at most two decimals and can be negative. Sums are exact, however large.
- If any amount isn't a number, print nothing on stdout and exit with code 2.

For example

    account,amount
    rent,-900.00
    "Smith, Jo",12.50
    rent,0.1

prints

    Smith, Jo	12.50
    rent	-899.90
