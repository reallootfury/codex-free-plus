#!/usr/bin/env python3
"""New, separate synthetic evaluation of the paragraph/fusion candidate."""
import eval_context_recall as harness

def buried(fact, separated=True):
    gap="\n" if separated else " "
    return ("The museum arranged ceramics, postcards, paintings and wooden models. "*25
            +gap+fact+gap+"Display cabinets contain brochures, decorative frames and old maps. "*70)

harness.CASES=[
    ("sync","The semaphore was released before the producer finished writing the shared buffer.",
     "Why could the reader observe a partially updated value?"),
    ("compiler","An inline assembly block omitted a memory clobber, permitting the compiler to reorder nearby accesses.",
     "What missing assembly constraint caused surrounding loads and stores to move?"),
    ("thermal","Dust obstructed the heatsink fins and reduced airflow despite the fan operating normally.",
     "Why was the cooling system ineffective even though its blower worked?"),
    ("scholarship","The award is renewed only when recipients maintain a minimum cumulative grade point average of three.",
     "What academic condition must recipients meet to keep receiving funding?"),
    ("writing","The paragraph merely summarized the plot without explaining how the narrator's diction developed the theme.",
     "Why did the literary commentary lack analysis of language?"),
    ("running","The athlete performed a progressive warmup followed by strides before the race.",
     "How did the competitor prepare for the event before the starting gun?"),
    ("prototype","The bracket warped because the adhesive cured unevenly while the assembly was clamped.",
     "Why did the bonded mounting component distort during fabrication?"),
    ("backup","The encryption key was saved in the same location as the encrypted backup.",
     "What weakness compromised the independence of the disaster recovery credentials?"),
    ("buried-graphics",buried("The render pass discarded the depth attachment before the subsequent lighting pass could reuse it."),
     "Why was the second graphics stage unable to access the earlier occlusion data?"),
    ("buried-admission",buried("The university required official examination scores sent directly by the testing organization."),
     "Which submission method was necessary for the standardized test results?"),
    ("buried-electronics",buried("The microcontroller reset whenever the motor started because the supply voltage temporarily collapsed."),
     "What electrical transient rebooted the embedded controller at motor startup?"),
    ("unstructured",buried("The fixture failed because its locating pin was shorter than the combined thickness of the spacers.",False),
     "Why could the positioning dowel not engage the mating part?"),
]
harness.NEGATIVES=[
    "What was the scholarship's dollar amount?",
    "What was the exact race finishing time?",
    "Which university was the application sent to?",
    "What is the chemical formula of table salt?",
    "Where do emperor penguins breed?",
    "Who wrote the novel Middlemarch?",
]

if __name__=="__main__":
    harness.main()
