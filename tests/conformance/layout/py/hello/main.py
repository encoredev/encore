"""The hello service: greets by name, in the words of the app's shared package."""

from fastapi import FastAPI

import encore
from words import greet

app = FastAPI()


@app.get("/hello/{name}")
async def hello(name: str) -> dict[str, str]:
    return {"message": greet(name)}


if __name__ == "__main__":
    encore.run(app)
