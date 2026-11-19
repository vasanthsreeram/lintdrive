# Hosted pricing

Hosted LintDrive plans are priced from what a full account costs to run. The target is a 50% profit on Cloudflare R2 costs and a 60% profit on PostgreSQL costs, after payment fees. Profit here means profit as a share of cost, so a 50% target sets the price at 1.5 times the cost.

| Plan | Storage | Monthly price | Profit on R2 when full | Profit when half full |
| --- | ---: | ---: | ---: | ---: |
| Free | 20 GB | $0 | — | — |
| Plus | 100 GB | $4 | 51% | 134% |
| Pro | 500 GB | $14 | 58% | 192% |
| Max | 1 TB | $26 | 56% | 199% |

The public page at `/pricing` shows these plans. Paid plans are listed as opening soon since the portal has no checkout yet.

## Costs behind the prices

Supplier prices were read on 19 November 2026.

| Cost | Rate | Source |
| --- | --- | --- |
| R2 Standard storage | $0.015 per GB each month | [Cloudflare R2 pricing](https://developers.cloudflare.com/r2/pricing/) |
| R2 writes (Class A) | $4.50 per million | Same page |
| R2 reads (Class B) | $0.36 per million | Same page |
| R2 downloads and deletes | Free | Same page |
| Card payments | 3.4% + $0.50, plus 0.5% for international cards | [Stripe Singapore pricing](https://stripe.com/en-sg/pricing) |
| PostgreSQL host and backups | $15 each month (assumed) | See below |

Each plan is costed as if the account stays full all month.

- **Storage.** Plan gigabytes × $0.015.
- **Requests.** An allowance of 10,000 uploads and 100,000 downloads each month, which costs $0.08. The portal makes one R2 write per upload and one R2 read per download.
- **PostgreSQL.** The database runs on HQC1 today and has no separate bill. The model uses $15 a month, the cost of moving it to a dedicated Singapore VPS with backup storage. That cost is shared across 25 paying accounts, or $0.60 each. One file takes well under a kilobyte of database space, so the cost is fixed for each server.
- **Payment fee.** 3.9% + $0.50 for each monthly charge, the international card rate.

The lowest price that meets both targets is:

```text
price = (1.5 × (storage + requests) + 1.6 × 0.60 + 0.50) ÷ (1 − 0.039)
```

That gives $3.99 for 100 GB, $13.35 for 500 GB and $25.06 for 1 TB. Each plan price is the next whole dollar above its minimum.

## What changes the profit

- **Usage.** Accounts rarely stay full. A half-full account more than doubles the profit share, as the table shows.
- **Currency conversion.** Stripe adds 2% when it converts a payment to another currency. With that fee, profit on total cost for a full account is 50% on Plus, 55% on Pro and 53% on Max.
- **Paying accounts.** With fewer than 25 paying accounts, each one carries more of the PostgreSQL cost. At 10 accounts the share is $1.50 and a full Plus account earns 9% on total cost. Pro and Max still earn 43% and 48%.
- **Free accounts.** A full free account costs $0.30 a month in R2 storage and pays nothing. A full Plus account's profit covers about four full free accounts. The portal does not cap how many accounts can sign up.
- **A different target.** If the target is 50% of the price (double the cost), the minimum prices become $5.37, $17.86 and $33.47.

## Moving an account to a paid plan

Each account's limit is the `quota_bytes` column of `lintdrive_accounts`. Until checkout exists, an operator sets it after payment. Run the statement with the account's email as the `psql` variable `email`.

```sql
-- Plus is 100 GB, Pro is 500 GB and Max is 1 TB (1000 GB).
UPDATE lintdrive.lintdrive_accounts SET quota_bytes = 100000000000 WHERE email = :'email';
```
