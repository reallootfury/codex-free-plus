import Foundation
import NaturalLanguage

struct Request: Decodable { let texts: [String] }
struct Response: Encodable {
    let revision: Int
    let dimensions: Int
    let vectors: [[Double]]
}

guard let embedding = NLEmbedding.sentenceEmbedding(for: .english),
      (16...2048).contains(embedding.dimension) else {
    fputs("Apple English sentence embedding is unavailable.\n", stderr)
    exit(2)
}
let decoder = JSONDecoder()
let encoder = JSONEncoder()
while let line = readLine() {
    do {
        guard line.utf8.count <= 256 * 1024,
              let data = line.data(using: .utf8) else { exit(3) }
        let request = try decoder.decode(Request.self, from: data)
        guard request.texts.count <= 48 else { exit(3) }
        var vectors: [[Double]] = []
        for text in request.texts {
            guard !text.isEmpty, text.utf8.count <= 4096,
                  let vector = embedding.vector(for: text),
                  vector.count == embedding.dimension, vector.allSatisfy({ $0.isFinite }) else { exit(3) }
            vectors.append(vector)
        }
        let output = try encoder.encode(Response(revision: embedding.revision,
                                                  dimensions: embedding.dimension,
                                                  vectors: vectors))
        FileHandle.standardOutput.write(output)
        FileHandle.standardOutput.write(Data([10]))
    } catch {
        fputs("Invalid local sentence embedding request.\n", stderr)
        exit(3)
    }
}
