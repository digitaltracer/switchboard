import Foundation
import Testing
@testable import SwitchboardKit

private func page(_ json: String) throws -> Schemas.Transcript {
    try JSONDecoder().decode(Schemas.Transcript.self, from: Data(json.utf8))
}

private let picture = #"{"id":"9-0-ab","media_type":"image/png","bytes":10,"width":4,"height":3}"#

@Test func aResultsPicturesJoinItsCallAndTheWorkItWasPartOf() throws {
    var c = Conversation()
    c.replace(with: try page(#"{"start":0,"end":10,"items":[{"id":"t1","kind":"tool","text":"Read x.png","done":false,"failed":false}]}"#))
    #expect(c.items[0].images == nil)
    c.append(try page(#"{"start":10,"end":20,"items":[{"id":"t1","kind":"tool","output":"[image]","done":true,"failed":false,"images":[\#(picture)]}]}"#), askedAfter: 10)
    #expect(c.items.count == 1 && c.items[0].images?.map(\.id) == ["9-0-ab"])
    guard case .work(let work)? = Turns.entries(c.items).first else { Issue.record("no work"); return }
    #expect(work.images.map(\.width) == [4])
}

@Test func aPagesPicturesWaitForTheirCallOnAnEarlierPage() throws {
    var c = Conversation()
    c.replace(with: try page(#"{"start":10,"end":20,"items":[{"id":"t1","kind":"tool","done":true,"failed":false,"images":[\#(picture)]}]}"#))
    #expect(c.items.isEmpty)
    c.prepend(try page(#"{"start":0,"end":10,"items":[{"id":"t1","kind":"tool","text":"Read x.png","done":false,"failed":false}]}"#), askedBefore: 10)
    #expect(c.items[0].done && c.items[0].images?.count == 1)
}
