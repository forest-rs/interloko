select: predicate thenCollect: transform
    "Build a collection of the transformed matches."
    | result |
    result := OrderedCollection new: self size.
    self do: [ :each |
        (predicate value: each) ifTrue: [
            result add: (transform value: each) ] ].
    ^ result asArray
