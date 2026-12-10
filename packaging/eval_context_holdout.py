#!/usr/bin/env python3
"""Independent synthetic retrieval holdout for Candidate 61 development.

Uses the existing authenticated local MCP evaluation harness. No private
conversations or network inference. Do not tune thresholds on this fixture
and subsequently present its results as an independent validation.
"""
import eval_context_recall as harness


def buried(fact):
    # The evidence is at the first-quarter region, deliberately outside
    # the legacy start/middle/end excerpt sampling strategy.
    before = "The museum display contains clay bowls and old maps. " * 38
    after = "The reading room has wooden chairs, curtains and shelves. " * 118
    body = before + "\n" + fact + "\n" + after
    start = body.index(fact)
    assert start > 640 and start + len(fact) < (len(body) - 640) // 2
    return body


harness.CASES = [
    ("leak", "The worker retained references to completed jobs in its registry, preventing garbage collection.",
     "Why did heap usage grow even after tasks finished?"),
    ("permissions", "The service account lacked write authorization on the destination directory.",
     "Why could the daemon read files but not save them in that folder?"),
    ("calibration", "The temperature probe was offset by two degrees compared with the reference instrument.",
     "What systematic error did the thermometer check uncover?"),
    ("scheduler", "Every job had the same priority and the queue was serviced strictly by arrival order.",
     "What policy prevented urgent tasks from overtaking earlier work?"),
    ("database", "The unique constraint rejected an attempt to create a second row with the same serial number.",
     "What prevented duplicate device records from being saved?"),
    ("materials", "The polymer softened after repeated exposure to elevated temperatures and the bracket warped.",
     "Why did the mounting piece lose its shape near the heater?"),
    ("aid", "The award is renewable provided enrollment remains full-time and satisfactory academic progress is maintained.",
     "What conditions must a recipient meet to keep the funding next year?"),
    ("running", "The first interval was much faster than the prescribed pace, causing a severe slowdown in the final repetitions.",
     "What pacing mistake made the athlete struggle to finish the workout?"),
    ("analysis", "The scatterplot displayed a curved pattern despite the linear fit having a high coefficient of determination.",
     "What evidence suggested that a straight-line model was unsuitable?"),
    ("shipping", "The parcel was returned because the address omitted the apartment designation.",
     "What missing delivery detail caused the package to go back to the sender?"),
    ("sound", "The microphone picked up vibrations transmitted directly from the desk through its rigid stand.",
     "Why were knocks on the table audible in the recording?"),
    ("power", "The adapter negotiated a lower USB power delivery profile than the equipment required.",
     "Why could the connected appliance not draw enough electrical power?"),
    ("long-cache", buried("A shared cache reused a stale result because the key omitted the compiler target architecture."),
     "Which missing build parameter caused artifacts for different processors to be mixed up?"),
    ("long-recovery", buried("The backup was unreadable because the encryption key was lost when the old machine was decommissioned."),
     "Why could the saved copy not be decrypted after retiring the previous computer?"),
    ("long-mechanical", buried("The hinge pin seized because moisture entered the joint and caused corrosion."),
     "What made the rotating joint impossible to move after water exposure?"),
    ("long-travel", buried("The reservation was cancelled because the passport validity did not satisfy the destination entry requirement."),
     "Which travel document issue caused the booking to be withdrawn?"),
]
harness.NEGATIVES = [
    "What was the exact serial number of the defective device?",
    "Which university originally issued the award?",
    "What was the athlete's finishing time in the championship?",
    "Which country was the booking for?",
    "Who composed the music for Swan Lake?",
    "How do monarch butterflies migrate?",
    "What is the boiling point of mercury?",
    "How many strings does a standard violin have?",
]

if __name__ == "__main__":
    harness.main()
