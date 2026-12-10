#!/usr/bin/env python3
"""New synthetic regression fixture for the preselected BGE 0.50 threshold.

Do not use these cases to tune the threshold; the separate development
calibration fixture in calibrate_bge.py is the selection basis.
"""
import eval_context_recall as harness

def buried(text):
    return ("The exhibition includes pottery, old photographs and painted landscapes. " * 29
            + "\n" + text + "\n"
            + "A wooden cabinet contains postcards, stationery and display labels. " * 112)

harness.CASES = [
    ("thread", "A lock inversion between the network callback and the shutdown routine deadlocked the process.",
     "Why did the application freeze while trying to exit?"),
    ("render", "The projection matrix used the wrong handedness and reversed the depth test.",
     "What made objects appear in front of geometry that should hide them?"),
    ("storage", "The external volume was mounted read-only after filesystem corruption was detected.",
     "Why was it impossible to write new files to the removable drive?"),
    ("build", "The linker selected an older shared library that did not export the newly introduced symbol.",
     "Why was the program unable to resolve the new function at startup?"),
    ("school", "The survey recruited only volunteers from the honors class, making the sample unrepresentative.",
     "What participant selection problem limited the generalizability of the study?"),
    ("funding", "The bursary excludes applicants who already hold a bachelor's degree.",
     "Which prior educational qualification makes a student ineligible for the grant?"),
    ("training", "The runner replaced speed intervals with low-intensity cycling during recovery week.",
     "What alternative exercise took the place of hard repetitions?"),
    ("delivery", "The recipient missed the courier because an adult signature was required.",
     "Why did the driver refuse to leave the shipment at the door?"),
    ("battery", "A faulty regulator drew current continuously even when the device was switched off.",
     "What caused the gadget to discharge while powered down?"),
    ("measurement", "The scale was never tared with the empty container, so every recorded mass was too high.",
     "What procedural mistake inflated the weight readings?"),
    ("material", "The fastener pulled out because the pilot hole exceeded the screw's minor diameter.",
     "Why did the threaded attachment fail to grip the wood?"),
    ("network", "The access point reused a crowded wireless channel, causing packet collisions and retransmissions.",
     "What interference issue reduced Wi-Fi throughput?"),
    ("long-resume", buried("The transaction receipt was stored only in volatile memory, so a restart repeated a previously committed payment."),
     "Why was a completed charge processed twice after rebooting?"),
    ("long-sensor", buried("The humidity sensor was installed next to the ventilation outlet and measured the supply air instead of the room."),
     "Why did the environmental readings fail to represent the occupied space?"),
    ("long-application", buried("The application was rejected because the transcript omitted the required final semester grades."),
     "What missing academic record caused the admission request to be denied?"),
    ("long-travel", buried("The ferry could not depart because heavy fog reduced visibility below the maritime safety minimum."),
     "Which weather condition prevented the boat from leaving port?"),
]
harness.NEGATIVES = [
    "What was the exact amount of the bursary?",
    "Which manufacturer produced the removable drive?",
    "What was the runner's personal best?",
    "Which port was the ferry departing from?",
    "How many planets have rings?",
    "What is the capital of Mongolia?",
    "Who wrote the opera Carmen?",
    "How do you grow tomatoes indoors?",
]

if __name__ == "__main__":
    harness.main()
