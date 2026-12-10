#!/usr/bin/env python3
"""Offline score inspection on a development fixture, not a held-out test."""
import argparse
from pathlib import Path
import numpy as np
from local_bge_embed import Embedder
from eval_context_recall import CASES, NEGATIVES

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bge-home", type=Path, required=True)
    args = parser.parse_args()
    model = Embedder(args.bge_home)
    bodies = [body for _, body, _ in CASES]
    for i in range(8):
        bodies.extend([f"QZ-{4100+i} and VTX-{5200+i} jointly identify the verified configuration.",
                       f"QZ-{4100+i} and VTX-{5200+i}9 identify a different configuration."])
    docs = np.asarray(model.encode(bodies))
    queries = np.asarray(model.encode([goal for _,_,goal in CASES] + NEGATIVES, query=True))
    scores = queries @ docs.T
    rank = np.argsort(-scores, axis=1)
    for i, (name,_,_) in enumerate(CASES):
        print(name, "rank", int(np.flatnonzero(rank[i]==i)[0])+1,
              "correct", round(float(scores[i,i]),4), "max",round(float(scores[i,rank[i,0]]),4))
    print("negative max:", [round(float(scores[i,rank[i,0]]),4) for i in range(len(CASES),len(queries))])
    for cutoff in [0.40,0.45,0.50,0.55,0.60,0.65,0.70]:
        r = [int(np.flatnonzero(rank[i]==i)[0])+1 if scores[i,i]>=cutoff else 0 for i in range(len(CASES))]
        print("threshold",cutoff,"top1",sum(x==1 for x in r),"top3",sum(0<x<=3 for x in r),
              "empty negatives",int((scores[len(CASES):].max(axis=1)<cutoff).sum()))

if __name__ == "__main__":
    main()
