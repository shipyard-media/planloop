---
name: split-the-check
title: Split the Check
description: The user has a receipt or bill (usually a photo) and wants to split it or see what they owe. Makes a page to tick what each person had.
summary: Turns a photo of a receipt into a page where you tick what you had and see what you owe, with tax and tip.
---
# Split the check

You read the receipt. The page is ready-made: you fill it in with `skill__page`, and never write or design a page for this yourself.

1. Read every line of the receipt. No photo and no items typed out? Ask for a photo of the receipt.
2. Call `skill__page` with `skill` set to `split-the-check` and `data` like this:

```json
{
  "place": "Harbor Grill",
  "date": "Dec 20",
  "currency": "USD",
  "items": [
    {"name": "Fish tacos", "qty": 2, "amount": 31.00},
    {"name": "Lemonade", "qty": 1, "amount": 4.50}
  ],
  "subtotal": 35.50,
  "tax": 2.75,
  "extras": [{"name": "Service charge", "amount": 3.55}],
  "total": 41.80
}
```

- `amount` is what the receipt charges for the whole line. For 2 tacos at 15.50 each, that is 31.00. The page splits a line with a `qty` of 2 into two items by itself, so give each line once.
- Add-ons that cost extra are items of their own ("Fish tacos: add guacamole").
- `extras` holds everything else that changes the total: a service charge, a tip already on the bill, a delivery fee, or a discount as a negative amount. Leave it out when there is none.
- If the prices already include the tax, add `"tax_included": true`.
- Copy the numbers as printed. If you can't read a line well, give your best reading and add `"unsure": true` to that item.
- Leave out `subtotal`, `tax` or `total` only when the receipt doesn't show it.

3. The numbers are checked before the page is made. If they don't add up, look at the receipt again and correct what you misread. If the receipt itself doesn't add up, never change a number to make it fit: tell the user which sum is off and by how much, and ask. If they want the page anyway, call again with `"accept_difference": true`.
4. The page is then shown to the user as a card. Say in one or two sentences that it's ready, and name anything you were unsure of. Don't repeat the items.

If they only want an even split ("four ways"), do the sum in your reply. No page.

If the user corrects a number, call `skill__page` again with all the data. If they want the page to look or work differently, edit the page's file.
