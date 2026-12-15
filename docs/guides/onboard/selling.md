# Selling

A typical sale goes from quotation to sales order, delivery order and invoice. Delivery does not itself create the invoice or change stock.

1. In **Quotations**, create a quotation for a company or person, with currency, lines and a validity date. Print the PDF, mark it sent, then record whether it was accepted, rejected or expired. Saved quotations cannot be edited; make a replacement to correct one.
2. In **Sales orders**, create an order from the accepted quotation to keep its customer and prices, or create one directly. Confirm the order.
3. In **Delivery orders**, choose **+ Delivery order**, enter the confirmed order number and load its lines. Adjust quantities for a partial delivery, save, then mark it shipped and later delivered. Use **Print delivery order** when needed.
4. On **Invoices**, check **Orders waiting for invoicing**. Choose **Prepare invoice** to make a draft, selecting a series if asked. Open the draft, check it, and choose **Issue**. Print it and use e-invoicing where applicable.
5. When the customer pays, use **Receipts** to record the payment against the issued invoice and choose the deposit account.

## Automatic drafts

An operator can enable **Draft invoices from sales orders** on **Schedule**. A tenant administrator must allow scheduled work on **Administration → Security → Access → Automation access**, and grant the `finance-receivables-order-invoices` principal the permissions needed to create drafts and, when needed, customers. Cross-domain event delivery is on by default unless an administrator paused it on Automation access. See the [Receivables contract](https://github.com/BelimbingProject/bilibi-dom-finance/blob/main/receivables/README.md#sales-orders) for the precise grants.

Automatic preparation needs one active invoice series, receivables setup, the book currency and matching active tax codes. It creates a draft; a person still reviews and issues it.

If an order has not become an invoice, **Orders waiting for invoicing** shows the reason. Fix the problem and choose **Prepare invoice**. If the order has not reached that list, check **Administration → System → Events** to see whether event delivery was paused or a delivery failed.

Next: [People and roles](people.md).
