collectPrices: items
    | total prices |
    total := 1 + .
    prices := items collect: [ :item |
        self record: .
        item price ].
    self log: { 'a.b'. 2 + . total }.
    self flush.
    ^prices
